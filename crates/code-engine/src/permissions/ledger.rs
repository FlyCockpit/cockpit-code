//! Reading the user's messages into the approval ledger, with the safety model.
use crate::{
    ApprovalEntry, Control, LedgerChange, Session,
    approval_ledger::{Reading, SYSTEM},
    schema::{EngineError, HistoryEvent},
    user_words::UserWords,
};
use code_config::PermissionMode;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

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
struct Waiting<'a> {
    reader: &'a Mutex<WordsReader>,
    /// When the review gives up waiting.
    deadline: tokio::time::Instant,
}
impl<'a> Waiting<'a> {
    fn new(reader: &'a Mutex<WordsReader>, deadline: tokio::time::Instant) -> Self {
        reader.lock().unwrap().waiting += 1;
        Self { reader, deadline }
    }
}
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut reader = self.reader.lock().unwrap();
        reader.waiting -= 1;
        // Only the review that stops it says why.
        if reader.waiting == 0
            && !reader.eager
            && let Some(reading) = reader.reading.as_ref().filter(|r| !r.is_cancelled())
        {
            reading.cancel();
            reader.late = tokio::time::Instant::now() >= self.deadline;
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
        &self,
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
            let limit = store.config().permissions.review_timeout_secs;
            let reading = async {
                let mut result = Err(EngineError::cancelled());
                for _ in 0..2 {
                    result = match self.review_request(&model, &request, &|| {}, &stop).await {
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
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(limit);
            let read = super::bounded(reading, cancel, &stop, deadline).await;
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
    /// Waits until every message the user sent is read, for a review that gives
    /// up at `deadline`.
    pub(crate) async fn read_ledger(
        self: &Arc<Self>,
        deadline: tokio::time::Instant,
    ) -> Result<(), EngineError> {
        let _waiting = Waiting::new(&self.reading_words, deadline);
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
