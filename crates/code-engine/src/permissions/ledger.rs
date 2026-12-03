//! Writing the user's messages into the approval ledger, with the safety model:
//! the writer proposes, the verifier checks, the engine applies.
use super::Clock;
use crate::{
    Control, LedgerChange,
    approval_ledger::{self as ledger, LedgerEntry, Proposal, VERIFIER, WRITER, Writing},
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
/// The writing of the user's messages into the approval ledger.
#[derive(Default)]
pub(crate) struct WordsReader {
    /// Ends this writing; `None` while nothing writes.
    pub(super) reading: Option<CancellationToken>,
    /// The reviews that wait for it.
    waiting: usize,
    /// It started when the user spoke and holds up nobody: it writes on alone.
    eager: bool,
    /// The user spoke while a stopped writing wound down: write on after it.
    restart: bool,
    /// It stopped because the last review waiting for it ran out of time, rather
    /// than because it was cancelled.
    late: bool,
    /// How far a stopped writing got with a message.
    pub(super) progress: Option<Progress>,
    /// Since when the writing waits for a model slot; so do the reviews waiting for it.
    pub(super) slot_wait: Option<tokio::time::Instant>,
    /// The clocks of the reviews waiting for it: its waits for a slot are theirs.
    followers: Vec<Arc<Clock>>,
}
impl WordsReader {
    /// The writing's wait for a slot began at `since`, or ended.
    fn slot_wait(&mut self, since: Option<tokio::time::Instant>) {
        self.slot_wait = since;
        for clock in &self.followers {
            match since {
                Some(since) => clock.begin(since),
                None => clock.end(),
            }
        }
    }
    fn progress(&mut self, words: &UserWords) -> &mut Progress {
        let progress = self.progress.take().filter(|p| p.message == words.message);
        self.progress.insert(progress.unwrap_or(Progress {
            message: words.message.clone(),
            written: None,
            stalls: 0,
        }))
    }
}
/// How far a message got, for the writing that takes it up again.
pub(super) struct Progress {
    message: String,
    /// What the writer proposed: only the verifier is left.
    pub(super) written: Option<Vec<Proposal>>,
    /// Writings stopped before they got any further.
    pub(super) stalls: u32,
}
/// A message whose writing stopped this often without getting further, each time
/// because the reviews waiting for it ran out of time, is settled as it stands: no
/// review can wait for it.
const STALLS: u32 = 2;
/// A message written: kept whole, or checked by the verifier, or why not.
pub(super) enum Outcome {
    Kept(LedgerChange),
    Checked(Writing, Result<ledger::Checked, String>),
}
/// Why a message settled without the verifier.
const LATE: &str = "checking it took longer than a review could wait";
/// A review that waits for the user's messages. When the last one gives up, a
/// writing that only they needed stops, for it may hold the model's only slot; its
/// message stays unwritten for the next review.
/// The writing's waits for a model slot are the review's from now on, whenever the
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
        // Late while it still waits with the writing: it may have run out of time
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
    /// A new message: writes it now where that cannot hold up anyone's model call,
    /// otherwise the first review that needs it does.
    pub(crate) fn user_spoke(self: &Arc<Self>) {
        let id = crate::exclusive::safety(&self.journal.lock().unwrap().settings);
        let store = self.config.lock().unwrap().clone();
        if super::safety_model(&store, id.as_deref()).is_ok_and(|m| self.reads_alone(&m)) {
            self.read_user_words(true);
        }
    }
    /// Whether writing with `model` may go on while no review waits: it cannot
    /// hold up a model call, and reviews will need what it writes.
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
                let written = control.write_words(&next, &cancel).await;
                let stalled = {
                    let mut reader = control.reading_words.lock().unwrap();
                    reader.progress(&next).stalls >= STALLS
                };
                let closing = || {
                    let work = control.title_work.lock().unwrap();
                    work.closing || work.cancel.is_cancelled()
                };
                // What the engine makes of it is settled against the rules as they
                // are when it is recorded: nothing else changes them meanwhile.
                let change = |control: &Control| match written {
                    _ if cancel.is_cancelled() => control.given_up(&next),
                    Ok(Outcome::Kept(change)) => change,
                    Ok(Outcome::Checked(writing, checked)) => {
                        control.settled(&writing, checked.as_ref().map_err(String::as_str))
                    }
                    Err(e) => control.unwritten(&next, e.message),
                };
                if cancel.is_cancelled() && (!stalled || closing()) {
                    continue;
                }
                let done = control
                    .ledger_store
                    .one_at_a_time(|| control.ledger_change(change(&control)));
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
    /// The message as it starts on its way into the ledger, with what the writer
    /// proposed for it before, if a stopped writing got that far.
    fn writing(&self, words: &UserWords) -> Writing {
        let live = self.live_rules();
        let (_, session) = self.session_rules();
        let kept = self
            .reading_words
            .lock()
            .unwrap()
            .progress(words)
            .written
            .clone();
        Writing::new(words, &session, live).proposed(kept)
    }
    /// The live rules of every level, as they stand now.
    fn live_rules(&self) -> Vec<LedgerEntry> {
        self.refresh_ledger_levels();
        self.session_rules().0
    }
    fn session_rules(&self) -> (Vec<LedgerEntry>, String) {
        let journal = self.journal.lock().unwrap();
        (journal.live_rules(), journal.header.id.clone())
    }
    /// The message could not be written: it is kept whole.
    fn unwritten(&self, words: &UserWords, reason: String) -> LedgerChange {
        Writing::unwritten(words, &self.session_rules().1, reason)
    }
    /// No review could wait for the message: what the writer proposed settles
    /// unverified, or the message is kept whole.
    fn given_up(&self, words: &UserWords) -> LedgerChange {
        let writing = self.writing(words);
        if self
            .reading_words
            .lock()
            .unwrap()
            .progress(words)
            .written
            .is_none()
        {
            return self.unwritten(
                words,
                "writing it took longer than a review could wait".into(),
            );
        }
        self.settled(&writing, Err(LATE))
    }
    /// What the engine makes of the message, given what the verifier found:
    /// project and global permissions the user's words removed end at once.
    fn settled(&self, writing: &Writing, checked: Result<&ledger::Checked, &str>) -> LedgerChange {
        writing.settle(checked, &self.live_rules(), |level, id| {
            self.ledger_store.change(level, |entries| {
                ledger::end_stored(entries, id, "removed at the user's word")
            })
        })
    }
    /// Writes one message with the safety model: the writer, then the verifier.
    pub(super) async fn write_words(
        self: &Arc<Self>,
        words: &UserWords,
        cancel: &CancellationToken,
    ) -> Result<Outcome, EngineError> {
        let store = self.config.lock().unwrap().clone();
        let id = crate::exclusive::safety(&self.journal.lock().unwrap().settings);
        // Without a model nothing was tried: the message waits, and the reviews
        // that need it fail as without a model.
        let Ok(model) = super::safety_model(&store, id.as_deref()) else {
            cancel.cancel();
            return Err(EngineError::cancelled());
        };
        // The model or the mode may have changed since the writing started: if it
        // can now hold up a model call, it writes only while a review waits.
        let alone = self.reads_alone(&model);
        {
            let mut reader = self.reading_words.lock().unwrap();
            reader.eager &= alone;
            if !reader.eager && reader.waiting == 0 {
                cancel.cancel();
                return Err(EngineError::cancelled());
            }
        }
        let mut writing = self.writing(words);
        if let Some(kept_whole) = writing.too_long() {
            return Ok(Outcome::Kept(kept_whole));
        }
        let mut further = false;
        if !writing.has_proposals() {
            let take = |answer: &str| writing.propose(answer);
            let written = self
                .ledger_call(&model, WRITER, writing.writer(), 2, take, cancel)
                .await;
            if let Ok(proposals) = &written {
                let mut reader = self.reading_words.lock().unwrap();
                let progress = reader.progress(words);
                (progress.written, progress.stalls) = (Some(proposals.clone()), 0);
                further = true;
            }
            self.stalled(words, further, cancel)?;
            writing = writing.proposed(Some(written?));
        }
        let take = |answer: &str| writing.verified(answer);
        let checked = self
            .ledger_call(&model, VERIFIER, writing.verifier(), 1, take, cancel)
            .await;
        self.stalled(words, further, cancel)?;
        Ok(Outcome::Checked(writing, checked.map_err(|e| e.message)))
    }
    /// Counts a stop that got no further, if the writing was stopped.
    fn stalled(
        &self,
        words: &UserWords,
        further: bool,
        cancel: &CancellationToken,
    ) -> Result<(), EngineError> {
        if !cancel.is_cancelled() {
            return Ok(());
        }
        let mut reader = self.reading_words.lock().unwrap();
        let late = reader.late;
        reader.progress(words).stalls += u32::from(!further && late);
        Err(EngineError::cancelled())
    }
    /// One call of the safety model for the ledger, within one review deadline,
    /// tried up to `attempts` times until `take` accepts its answer.
    async fn ledger_call<T>(
        self: &Arc<Self>,
        model: &crate::model::Model,
        system: &str,
        text: String,
        attempts: usize,
        mut take: impl FnMut(&str) -> Result<T, &'static str>,
        cancel: &CancellationToken,
    ) -> Result<T, EngineError> {
        let store = self.config.lock().unwrap().clone();
        let session = self.journal.lock().unwrap().header.id.clone();
        let event = HistoryEvent::User {
            text,
            attachments: vec![],
        };
        let mut request = model.prepare(system, &[], &[event], &format!("{session}:approvals"))?;
        request.session_id = session;
        request.agent_id = "root".into();
        request.kind = "safety".into();
        let stop = cancel.child_token();
        let control = self.clone();
        let clock = Clock::for_review(store.config()).telling(move |since| {
            control.reading_words.lock().unwrap().slot_wait(since);
            control.changed.notify_waiters();
        });
        let calling = async {
            let mut result = Err(EngineError::cancelled());
            for _ in 0..attempts {
                // Ledger entries are stored under root, but this writer is session
                // work: acquiring its slot must not start a root turn or yield any
                // agent's reservation through a parent link.
                let completion = async {
                    let waiting = clock.slot_wait();
                    let _slot = self.scheduler.review_detached(model, &stop).await?;
                    drop(waiting);
                    self.auxiliary_unscheduled(model, &request, &stop).await
                };
                result = match completion.await {
                    Ok(done) if done.status.executable() && done.tool_calls.is_empty() => {
                        take(&done.text).map_err(EngineError::bad)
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
        let called = super::bounded(calling, cancel, &stop, &clock).await;
        let mut reader = self.reading_words.lock().unwrap();
        // Out of time while other reviews still wait: stopped as if the last one
        // gave up, so overlapping reviews change nothing.
        if matches!(&called, Err(e) if e.is::<super::TimedOut>()) && !reader.eager {
            cancel.cancel();
            reader.late = true;
        }
        drop(reader);
        if cancel.is_cancelled() {
            return Err(EngineError::cancelled());
        }
        called.map_err(|e| EngineError::bad(e.to_string()))?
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
    /// Waits until every message the user sent is written, for a review that gives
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
