//! Session-local frontend queue. Delivery is committed before an entry leaves the queue.
use crate::{Control, Session, State, schema::*};
use code_config::QueueClass;
use futures_util::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeSet, sync::Arc};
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
    /// Stable idempotency key for live mid-turn steering of external roots.
    steer_id: String,
    /// When `Some(steer_id)`, this root entry is currently being sent via a live
    /// steer RPC and cannot be edited, unqueued, reclassified, or double-delivered.
    in_flight: Option<String>,
    /// True when this entry's `UserWords` were already durably admitted into the
    /// journal (e.g. pre-dispatch live steer demoted on definite refusal, or
    /// explicit user resend of an indeterminate steer) so `deliver_queue` does
    /// not duplicate `UserWords`.
    words_already_committed: bool,
    /// When `Some(steer_id)`, this queued entry carries a durable `Refused` or
    /// `ResolvedResend` root-steer record that must be atomically marked
    /// `Delivered` when delivered (or `ResolvedDismiss` if unqueued) so restart
    /// never loses or duplicates it.
    pending_delivery_steer_id: Option<String>,
    /// When `Some(sender)`, this entry is untrusted system/job mail (e.g., a user-action
    /// result resuming an ended child) and MUST be committed as `HistoryEvent::Message`
    /// with `words = None`, NEVER as human-typed `HistoryEvent::User`.
    mail_from: Option<String>,
    /// Structured source item ID for user-action results so drop/ack never rely on
    /// substring matching against arbitrary text.
    source_item_id: Option<String>,
    /// Structured `(heartbeat_id, goal_generation)` for queued heartbeat check-ins so
    /// delivery can validate generation and heartbeat lifecycle under the journal lock.
    heartbeat_meta: Option<(String, u64)>,
}

/// Result of atomically attempting to claim the head root `Steer` entry for
/// confirmed live mid-turn delivery (strict FIFO, at most one in flight).
pub(crate) enum RootSteerClaim {
    None,
    BlockedByAttachment,
    AlreadyInFlight,
    Claimed {
        queue_id: u64,
        steer_id: String,
        message: QueuedMessage,
        words_already_committed: bool,
        pending_delivery_steer_id: Option<String>,
    },
}
// Session owns state access; Control only schedules this launch capability.
type MailContinuation = Arc<
    dyn Fn(String, CancellationToken) -> BoxFuture<'static, Result<(), EngineError>> + Send + Sync,
>;
/// A held compaction and an active model switch are mutually exclusive.
#[derive(Default)]
enum Compaction {
    #[default]
    Idle,
    Held(QueuedCompaction),
    Running(Option<String>),
}
#[derive(Default)]
pub(crate) struct Queue {
    resume: Option<MailContinuation>,
    pending: BTreeSet<String>,
    retry: BTreeSet<String>,
    explicit_retry: BTreeSet<String>,
    // Permanent refusals wait for enqueue/reclassify; finishes retry capacity only.
    refused: std::collections::BTreeMap<String, String>,
    #[cfg(test)]
    pub(crate) fail_delivery: Option<usize>,
    #[cfg(test)]
    pub(crate) before_mail_commit: Option<(
        usize,
        tokio::sync::oneshot::Sender<()>,
        std::sync::mpsc::Receiver<()>,
    )>,
    #[cfg(test)]
    finish_pauses: std::collections::HashMap<(String, &'static str), Arc<FinishPause>>,
    next: u64,
    entries: Vec<Entry>,
    compaction: Compaction,
}
impl Queue {
    pub(crate) fn push(
        &mut self,
        agent: &str,
        text: String,
        attachments: Vec<Attachment>,
        class: QueueClass,
    ) -> u64 {
        self.push_with_words_committed(agent, text, attachments, class, false)
    }
    pub(crate) fn push_with_words_committed(
        &mut self,
        agent: &str,
        text: String,
        attachments: Vec<Attachment>,
        class: QueueClass,
        words_already_committed: bool,
    ) -> u64 {
        self.next += 1;
        let id = self.next;
        self.entries.push(Entry {
            message: QueuedMessage {
                id,
                agent: agent.into(),
                text,
                attachments,
                class,
            },
            since: Instant::now(),
            steer_id: uuid::Uuid::new_v4().to_string(),
            in_flight: None,
            words_already_committed,
            pending_delivery_steer_id: None,
            mail_from: None,
            source_item_id: None,
            heartbeat_meta: None,
        });
        id
    }
    /// Enqueue a durable `Refused` or `ResolvedResend` root steer awaiting
    /// next-turn delivery. When `ahead_of_next_turn` is true (user `/steer resend`),
    /// inserts before ordinary root `NextTurn` follow-ups so causal FIFO order is
    /// preserved ahead of dependent follow-ups.
    pub(crate) fn push_root_pending_delivery(
        &mut self,
        text: String,
        durable_steer_id: String,
        ahead_of_next_turn: bool,
    ) -> u64 {
        self.next += 1;
        let id = self.next;
        let entry = Entry {
            message: QueuedMessage {
                id,
                agent: "root".into(),
                text,
                attachments: vec![],
                class: QueueClass::NextTurn,
            },
            since: Instant::now(),
            steer_id: uuid::Uuid::new_v4().to_string(),
            in_flight: None,
            words_already_committed: true,
            pending_delivery_steer_id: Some(durable_steer_id),
            mail_from: None,
            source_item_id: None,
            heartbeat_meta: None,
        };
        if ahead_of_next_turn
            && let Some(pos) = self.entries.iter().position(|e| {
                e.message.agent == "root"
                    && e.mail_from.is_none()
                    && e.message.class == QueueClass::NextTurn
                    && e.pending_delivery_steer_id.is_none()
            })
        {
            self.entries.insert(pos, entry);
        } else {
            self.entries.push(entry);
        }
        id
    }
    /// Enqueue untrusted system/job mail to wake/resume a child without ever promoting
    /// it to human-typed `UserWords` / `HistoryEvent::User`.
    pub(crate) fn push_mail(
        &mut self,
        agent: &str,
        from: &str,
        text: String,
        source_item_id: Option<String>,
    ) -> u64 {
        self.next += 1;
        let id = self.next;
        self.entries.push(Entry {
            message: QueuedMessage {
                id,
                agent: agent.into(),
                text,
                attachments: vec![],
                class: QueueClass::NextTurn,
            },
            since: Instant::now(),
            steer_id: String::new(),
            in_flight: None,
            words_already_committed: false,
            pending_delivery_steer_id: None,
            mail_from: Some(from.into()),
            source_item_id,
            heartbeat_meta: None,
        });
        id
    }
    /// Enqueue a heartbeat check-in with structured `(heartbeat_id, goal_generation)` metadata.
    pub(crate) fn push_heartbeat_mail(
        &mut self,
        agent: &str,
        text: String,
        heartbeat_id: String,
        goal_generation: u64,
    ) -> u64 {
        self.next += 1;
        let id = self.next;
        self.entries.push(Entry {
            message: QueuedMessage {
                id,
                agent: agent.into(),
                text,
                attachments: vec![],
                class: QueueClass::NextTurn,
            },
            since: Instant::now(),
            steer_id: String::new(),
            in_flight: None,
            words_already_committed: false,
            pending_delivery_steer_id: None,
            mail_from: Some("jobs".into()),
            source_item_id: None,
            heartbeat_meta: Some((heartbeat_id, goal_generation)),
        });
        id
    }
    /// Remove stranded system mail entries for `agent` by exact structured `source_item_id`.
    pub(crate) fn drop_mail(&mut self, agent: &str, source_item_id: &str) {
        self.entries.retain(|e| {
            !(e.message.agent == agent
                && e.mail_from.is_some()
                && e.source_item_id.as_deref() == Some(source_item_id))
        });
    }
    fn messages(&self, agent: &str) -> Vec<QueuedMessage> {
        self.entries
            .iter()
            .filter(|e| e.message.agent == agent && e.mail_from.is_none())
            .map(|e| e.message.clone())
            .collect()
    }
    fn reclassify(
        &mut self,
        id: u64,
        class: QueueClass,
        check: impl FnOnce(&str) -> Result<(), EngineError>,
    ) -> Result<String, EngineError> {
        let entry = self
            .entries
            .iter_mut()
            .find(|e| e.message.id == id && e.mail_from.is_none())
            .ok_or_else(|| EngineError::bad("that message was already sent"))?;
        if entry.in_flight.is_some() {
            return Err(EngineError::bad("that message is currently being sent"));
        }
        check(&entry.message.agent)?;
        // A promotion starts its wait when it first becomes steering.
        if entry.message.class == QueueClass::NextTurn && class != QueueClass::NextTurn {
            entry.since = Instant::now();
        }
        entry.message.class = class;
        Ok(entry.message.agent.clone())
    }
    fn is_admitted(&self, id: u64) -> bool {
        self.entries
            .iter()
            .any(|e| e.message.id == id && e.mail_from.is_none() && e.words_already_committed)
    }
    fn remove_with(
        &mut self,
        id: u64,
        reject_admitted: bool,
        before_remove: impl FnOnce(Option<&str>) -> Result<(), EngineError>,
    ) -> Result<Option<(QueuedMessage, usize)>, EngineError> {
        let Some(index) = self
            .entries
            .iter()
            .position(|e| e.message.id == id && e.mail_from.is_none())
        else {
            return Ok(None);
        };
        if self.entries[index].in_flight.is_some() {
            return Err(EngineError::bad("that message is currently being sent"));
        }
        if reject_admitted && self.entries[index].words_already_committed {
            return Err(EngineError::bad(
                "this message was already admitted to safety review · delete it or send a new message",
            ));
        }
        let pending_sid = self.entries[index].pending_delivery_steer_id.clone();
        before_remove(pending_sid.as_deref())?;
        Ok(Some((self.entries.remove(index).message, index)))
    }
    /// Atomically claim the head root `Steer` entry for live mid-turn dispatch.
    /// Strict FIFO: if the head `Steer` carries attachments, pauses live
    /// steering so later text-only steers never overtake it.
    pub(crate) fn claim_next_root_live_steer(&mut self) -> RootSteerClaim {
        if self
            .entries
            .iter()
            .any(|e| e.message.agent == "root" && e.in_flight.is_some())
        {
            return RootSteerClaim::AlreadyInFlight;
        }
        let Some(entry) = self.entries.iter_mut().find(|e| {
            e.message.agent == "root"
                && e.mail_from.is_none()
                && e.message.class == QueueClass::Steer
        }) else {
            return RootSteerClaim::None;
        };
        if !entry.message.attachments.is_empty() {
            return RootSteerClaim::BlockedByAttachment;
        }
        entry.in_flight = Some(entry.steer_id.clone());
        RootSteerClaim::Claimed {
            queue_id: entry.message.id,
            steer_id: entry.steer_id.clone(),
            message: entry.message.clone(),
            words_already_committed: entry.words_already_committed,
            pending_delivery_steer_id: entry.pending_delivery_steer_id.clone(),
        }
    }
    pub(crate) fn has_root_text_steer(&self) -> bool {
        if self
            .entries
            .iter()
            .any(|e| e.message.agent == "root" && e.in_flight.is_some())
        {
            return false;
        }
        self.entries
            .iter()
            .find(|e| {
                e.message.agent == "root"
                    && e.mail_from.is_none()
                    && e.message.class == QueueClass::Steer
            })
            .is_some_and(|e| e.message.attachments.is_empty())
    }
    pub(crate) fn complete_root_live_steer(
        &mut self,
        queue_id: u64,
        steer_id: &str,
    ) -> Option<QueuedMessage> {
        let idx = self.entries.iter().position(|e| {
            e.message.id == queue_id
                && e.message.agent == "root"
                && e.in_flight.as_deref() == Some(steer_id)
        })?;
        Some(self.entries.remove(idx).message)
    }
    pub(crate) fn release_root_live_steer(
        &mut self,
        queue_id: u64,
        steer_id: &str,
        demote_to_next_turn: bool,
        words_committed: bool,
        durable_refused_steer_id: Option<&str>,
    ) {
        if let Some(entry) = self.entries.iter_mut().find(|e| {
            e.message.id == queue_id
                && e.message.agent == "root"
                && e.in_flight.as_deref() == Some(steer_id)
        }) {
            entry.in_flight = None;
            if demote_to_next_turn {
                entry.message.class = QueueClass::NextTurn;
            }
            if words_committed {
                entry.words_already_committed = true;
            }
            if let Some(durable_id) = durable_refused_steer_id {
                entry.pending_delivery_steer_id = Some(durable_id.to_owned());
                // Rotate live-steer attempt ID after a confirmed zero-execution
                // refusal so reclassifying back to Steer on a later turn never
                // collides with the Refused record.
                entry.steer_id = uuid::Uuid::new_v4().to_string();
            }
        }
    }
    pub(crate) fn demote_root_steers_to_next_turn(&mut self) -> bool {
        let mut changed = false;
        for entry in &mut self.entries {
            if entry.message.agent == "root"
                && entry.mail_from.is_none()
                && entry.in_flight.is_none()
                && entry.message.class == QueueClass::Steer
            {
                entry.message.class = QueueClass::NextTurn;
                changed = true;
            }
        }
        changed
    }
    pub(crate) fn is_steer_in_flight(&self, steer_id: &str) -> bool {
        self.entries
            .iter()
            .any(|e| e.in_flight.as_deref() == Some(steer_id))
    }
    pub(crate) fn release_all_root_in_flight(&mut self) {
        for entry in &mut self.entries {
            if entry.message.agent == "root" {
                entry.in_flight = None;
            }
        }
    }
    fn hold_compaction(
        &mut self,
        focus: Option<String>,
        model: Option<String>,
    ) -> Result<(), EngineError> {
        match &mut self.compaction {
            Compaction::Idle => {
                self.compaction = Compaction::Held(QueuedCompaction { focus, model })
            }
            Compaction::Held(held) => {
                held.focus = focus.or(held.focus.take());
                held.model = model.or(held.model.take());
            }
            Compaction::Running(_) => {
                return Err(EngineError::bad("a compaction is already running"));
            }
        }
        Ok(())
    }
    fn pending_compaction(&self) -> Option<QueuedCompaction> {
        match &self.compaction {
            Compaction::Held(held) => Some(held.clone()),
            _ => None,
        }
    }
    fn switching_model(&self) -> Option<String> {
        match &self.compaction {
            Compaction::Running(model) => model.clone(),
            _ => None,
        }
    }
    fn switched_model(&mut self) {
        if matches!(self.compaction, Compaction::Running(_)) {
            self.compaction = Compaction::Idle;
        }
    }
    fn bind(&mut self, resume: MailContinuation) {
        assert!(
            self.resume.is_none(),
            "mail runner is bound once at session creation"
        );
        self.resume = Some(resume);
    }
    pub(crate) fn has_resume(&self) -> bool {
        self.resume.is_some()
    }
    pub(crate) fn request_continuation(&mut self, id: &str) {
        self.refused.remove(id);
        if self.pending.contains(id) {
            self.explicit_retry.insert(id.into());
        }
    }
    /// Reserve each eligible recipient once; remember kicks during a pending attempt.
    fn reserve_continuations(
        &mut self,
        only: Option<&str>,
        ready: impl Fn(&str) -> bool,
    ) -> Option<(MailContinuation, Vec<String>)> {
        let resume = self.resume.clone()?;
        let recipients: BTreeSet<_> = self
            .entries
            .iter()
            .map(|e| e.message.agent.clone())
            .filter(|id| {
                only.is_none_or(|only| only == id) && !self.refused.contains_key(id) && ready(id)
            })
            .collect();
        let mut reserved = Vec::new();
        for id in recipients {
            if self.pending.insert(id.clone()) {
                reserved.push(id);
            } else {
                // A capacity-releasing finish must survive a racing refusal.
                self.retry.insert(id);
            }
        }
        Some((resume, reserved))
    }
    #[cfg(test)]
    pub(crate) fn continuation_pending(&self, id: &str) -> bool {
        self.pending.contains(id)
    }
    fn finish_continuation(&mut self, id: &str, refusal: Option<String>) -> bool {
        self.pending.remove(id);
        let explicit = self.explicit_retry.remove(id);
        let retry = self.retry.remove(id);
        let permanent = refusal.is_some();
        if let Some(reason) = refusal.filter(|_| !explicit) {
            self.refused.insert(id.into(), reason);
        }
        explicit || (!permanent && retry)
    }
    pub(crate) fn refusal(&self, id: &str) -> Option<String> {
        self.refused.get(id).cloned()
    }
    fn refuse_delivery(&mut self, id: &str, error: &EngineError) {
        // Automatic kicks cannot retry a failed delivery; explicit retries survive.
        self.retry.remove(id);
        if !self.explicit_retry.contains(id) {
            self.refused.insert(id.into(), error.to_string());
        }
    }
    pub(crate) fn admit_parent_continuation(&mut self, id: &str) {
        self.request_continuation(id);
    }
    pub(crate) fn mail_pending(&self) -> bool {
        !self.pending.is_empty()
    }
    pub(crate) fn has_mail(&self, agent: &str, next_turn: bool) -> bool {
        self.entries.iter().any(|e| {
            e.message.agent == agent
                && e.in_flight.is_none()
                && (next_turn || e.mail_from.is_some() || e.message.class != QueueClass::NextTurn)
        })
    }
    pub(crate) fn peek_heartbeat_mail(&self, agent: &str) -> Option<(u64, String, String, u64)> {
        self.entries.iter().find_map(|e| {
            if e.message.agent == agent
                && e.mail_from.is_some()
                && let Some((ref hb_id, goal_gen)) = e.heartbeat_meta
            {
                Some((
                    e.message.id,
                    e.message.text.clone(),
                    hb_id.clone(),
                    goal_gen,
                ))
            } else {
                None
            }
        })
    }
    pub(crate) fn remove_mail_by_id(&mut self, id: u64) {
        self.entries
            .retain(|e| !(e.message.id == id && e.mail_from.is_some()));
    }
    pub(crate) fn has_heartbeat_mail(&self, agent: &str) -> bool {
        self.entries
            .iter()
            .any(|e| e.message.agent == agent && e.heartbeat_meta.is_some())
    }
    pub(crate) fn drop_heartbeat_mail(&mut self, agent: Option<&str>, hb_id: Option<&str>) -> bool {
        let before = self.entries.len();
        self.entries.retain(|e| {
            if agent.is_some_and(|a| e.message.agent != a) {
                return true;
            }
            let Some((entry_hb_id, _)) = &e.heartbeat_meta else {
                return true;
            };
            match hb_id {
                None => false,
                Some(id) => entry_hb_id != id,
            }
        });
        self.entries.len() != before
    }
    fn has_interrupt(&self, agent: &str) -> bool {
        self.entries
            .iter()
            .any(|e| e.message.agent == agent && e.message.class == QueueClass::Interrupt)
    }
    pub(crate) fn has_root_interrupt(&self) -> bool {
        self.has_interrupt("root")
    }
    fn steering_since(&self, agent: &str) -> Option<Instant> {
        self.entries
            .iter()
            .filter(|e| e.message.agent == agent && e.message.class == QueueClass::Steer)
            .map(|e| e.since)
            .min()
    }
    /// Commit each selected message before removing it; a failed commit leaves it held.
    /// A zero-delivery startup refusal is latched before explicit actions can race it.
    fn deliver(
        &mut self,
        agent: &str,
        next_turn: bool,
        mail_start: bool,
        prepare: impl FnOnce() -> Result<(), EngineError>,
        mut commit: impl FnMut(
            &QueuedMessage,
            Option<&str>,
            Option<&str>,
            Option<(&str, u64)>,
            bool,
            Option<&str>,
        ) -> Result<bool, EngineError>,
    ) -> (usize, usize, usize, Result<bool, EngineError>) {
        let total = self
            .entries
            .iter()
            .filter(|e| {
                e.message.agent == agent
                    && e.in_flight.is_none()
                    && (next_turn
                        || e.mail_from.is_some()
                        || e.message.class != QueueClass::NextTurn)
            })
            .count();
        let mut delivered = 0;
        let mut dropped_stale = 0;
        let mut index = 0;
        let result = (|| {
            prepare()?;
            while index < self.entries.len() {
                let m = &self.entries[index].message;
                let mail_from = self.entries[index].mail_from.as_deref();
                let source_item_id = self.entries[index].source_item_id.as_deref();
                let heartbeat_meta = self.entries[index]
                    .heartbeat_meta
                    .as_ref()
                    .map(|(id, generation)| (id.as_str(), *generation));
                let words_already_committed = self.entries[index].words_already_committed;
                let pending_delivery_steer_id =
                    self.entries[index].pending_delivery_steer_id.as_deref();
                if m.agent != agent
                    || self.entries[index].in_flight.is_some()
                    || (!next_turn && mail_from.is_none() && m.class == QueueClass::NextTurn)
                {
                    index += 1;
                    continue;
                }
                #[cfg(test)]
                if let Some(left) = &mut self.fail_delivery {
                    if *left == 0 {
                        self.fail_delivery = None;
                        return Err(EngineError::bad("injected mail commit failure"));
                    }
                    *left -= 1;
                }
                #[cfg(test)]
                if let Some((left, _, _)) = &mut self.before_mail_commit {
                    if *left == 0 {
                        let (_, entered, release) = self.before_mail_commit.take().unwrap();
                        entered.send(()).unwrap();
                        release.recv_timeout(Duration::from_secs(30)).unwrap();
                    } else {
                        *left -= 1;
                    }
                }
                let committed = commit(
                    m,
                    mail_from,
                    source_item_id,
                    heartbeat_meta,
                    words_already_committed,
                    pending_delivery_steer_id,
                )?;
                self.entries.remove(index);
                if committed {
                    delivered += 1;
                } else {
                    dropped_stale += 1;
                }
            }
            Ok(delivered > 0)
        })();
        if mail_start
            && delivered == 0
            && let Err(error) = &result
        {
            self.refuse_delivery(agent, error);
        }
        (total, delivered, dropped_stale, result)
    }
    /// Report a dropped compaction in the same critical section as its removal.
    fn drop_compaction(&mut self, dropped: impl FnOnce(QueuedCompaction)) -> bool {
        match std::mem::take(&mut self.compaction) {
            Compaction::Held(held) => {
                dropped(held);
                true
            }
            other => {
                self.compaction = other;
                false
            }
        }
    }
    fn start_compaction(&mut self) -> Option<QueuedCompaction> {
        match std::mem::take(&mut self.compaction) {
            Compaction::Held(held) => {
                self.compaction = Compaction::Running(held.model.clone());
                Some(held)
            }
            other => {
                self.compaction = other;
                None
            }
        }
    }
    fn has_compaction(&self) -> bool {
        matches!(self.compaction, Compaction::Held(_))
    }
    fn choose_model(
        &mut self,
        switch: bool,
        commit: impl FnOnce() -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        if switch && self.switching_model().is_none() {
            return Ok(());
        }
        commit()?;
        match &mut self.compaction {
            Compaction::Held(held) => held.model = None,
            Compaction::Running(model) => *model = None,
            Compaction::Idle => {}
        }
        Ok(())
    }
    #[cfg(test)]
    fn pause_finish(&mut self, id: &str, phase: &'static str) -> Arc<FinishPause> {
        let pause = Arc::new(FinishPause::default());
        self.finish_pauses.insert((id.into(), phase), pause.clone());
        pause
    }
    #[cfg(test)]
    fn take_finish_pause(&mut self, id: &str, phase: &'static str) -> Option<Arc<FinishPause>> {
        self.finish_pauses.remove(&(id.into(), phase))
    }
}
impl Session {
    pub(crate) fn configure_mail(&self) {
        let state = Arc::downgrade(&self.state);
        self.control
            .queue
            .lock()
            .unwrap()
            .bind(Arc::new(move |id, cancel| {
                let state = state.clone();
                Box::pin(async move {
                    let state = state
                        .upgrade()
                        .ok_or_else(|| EngineError::bad("session is gone"))?;
                    let state = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return Err(EngineError::cancelled()),
                        state = state.lock() => state,
                    };
                    #[cfg(test)]
                    state.control.mail_pause(&id, "admit").await;
                    crate::tree::resume_mail_child(&state, &id, &cancel).await
                })
            }));
    }

    pub fn active_root_harness_name(&self) -> Option<String> {
        self.control
            .active_root_harness_model()
            .map(|(harness, _)| harness)
    }

    /// `(harness_name, supports_confirmed_live_steer)` when the main/root agent
    /// is an external harness, or `None` for native models.
    pub fn root_harness_live_steer_status(&self) -> Option<(String, bool)> {
        self.control.root_harness_supports_live_steer()
    }

    /// Pending external-harness root steers whose delivery outcome was
    /// indeterminate and await explicit user resolution (`Resend` or `Dismiss`).
    pub fn indeterminate_steers(&self) -> Vec<IndeterminateSteer> {
        self.control.indeterminate_steers()
    }

    /// Explicitly resolve a pending indeterminate root steer by exact ID, unique
    /// prefix, or empty string (when exactly one is pending).
    /// Returns `Ok(Some(queue_id))` on `Resend` and `Ok(None)` on `Dismiss`.
    pub fn resolve_indeterminate_steer(
        &self,
        steer_id_or_prefix: &str,
        resolution: IndeterminateSteerResolution,
    ) -> Result<Option<u64>, EngineError> {
        self.control.check_owner()?;
        if self.coordinator.lock().unwrap().closing {
            return Err(EngineError::bad("session is closing"));
        }
        let mut queue = self.control.queue.lock().unwrap();
        let target = {
            let j = self.control.journal.lock().unwrap();
            j.resolve_indeterminate_target(steer_id_or_prefix, |sid| queue.is_steer_in_flight(sid))?
        };
        let status = match resolution {
            IndeterminateSteerResolution::Resend => RootSteerStatus::ResolvedResend,
            IndeterminateSteerResolution::Dismiss => RootSteerStatus::ResolvedDismiss,
        };
        self.control.commit(
            "root",
            HistoryEvent::RootSteer {
                steer_id: target.steer_id.clone(),
                status,
                text: String::new(),
                harness: target.harness.clone(),
                reason: None,
            },
        )?;
        let queued_id = if resolution == IndeterminateSteerResolution::Resend {
            let id = queue.push_root_pending_delivery(
                target.text.clone(),
                target.steer_id.clone(),
                true,
            );
            queue.request_continuation("root");
            Some(id)
        } else {
            None
        };
        drop(queue);
        self.control.emit(EngineEvent::IndeterminateSteerResolved {
            steer_id: target.steer_id,
            resolution,
        });
        self.control.queue_changed();
        self.control.changed.notify_waiters();
        self.control.resume_for_mail(None);
        self.wake_queue_turn();
        Ok(queued_id)
    }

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
        mut class: QueueClass,
    ) -> Result<u64, EngineError> {
        self.control.check_owner()?;
        let agent = self.resolve_agent_id(agent)?;
        let agent = agent.as_str();
        let (closing, root_active) = {
            let c = self.coordinator.lock().unwrap();
            (c.closing, c.active.is_some())
        };
        if closing {
            return Err(EngineError::bad("session is closing"));
        }
        let external_root_steer = if agent == "root" {
            self.control.root_harness_supports_live_steer()
        } else {
            None
        };
        // External-harness main agents without confirmed synchronous live-steer
        // RPCs queue messages for the next turn (Interrupt still cancels/replaces).
        if let Some((_, supports_live_steer)) = &external_root_steer
            && !supports_live_steer
            && class == QueueClass::Steer
        {
            class = QueueClass::NextTurn;
        }
        if agent == "root" && class == QueueClass::Interrupt {
            self.control.pause_goal("user")?;
        }
        {
            let j = self.control.journal.lock().unwrap();
            let target = j
                .agents
                .get(agent)
                .ok_or_else(|| EngineError::bad("agent not found"))?;
            refuse_stopped(agent, &target.status)?;
        }
        let (text, attachments) = self.import_attachment_tags(text.into(), attachments)?;
        // External harness children take direct mid-turn steering (or end-of-turn
        // queue for grok/opencode) and interrupt (= cancel + send) natively.
        if agent != "root" && self.control.external_harnesses.get(agent).is_some() {
            if !attachments.is_empty() {
                return Err(EngineError::bad(
                    "file attachments are not supported when messaging external harness children",
                ));
            }
            self.control.user_prompted(agent, "")?;
            self.control
                .steer_external_harness("user", agent, text, class, None)?;
            self.control.queue_changed();
            return Ok(0);
        }
        // The user wrote to the agent: what they allowed it for one time ends now,
        // not only when the message is delivered.
        self.control.user_prompted(agent, "")?;
        let mut queue = self.control.queue.lock().unwrap();
        {
            let j = self.control.journal.lock().unwrap();
            let target = j
                .agents
                .get(agent)
                .ok_or_else(|| EngineError::bad("agent not found"))?;
            refuse_stopped(agent, &target.status)?;
        }
        let has_attachments = !attachments.is_empty();
        let id = queue.push(agent, text, attachments, class);
        queue.request_continuation(agent);
        drop(queue);
        if class != QueueClass::NextTurn {
            self.resume_discussion(agent);
        }
        self.control.resume_for_mail(Some(agent));
        self.control.queue_changed();
        if let Some((harness_name, supports_live_steer)) = external_root_steer
            && root_active
            && class != QueueClass::Interrupt
        {
            if !supports_live_steer {
                self.control.emit(EngineEvent::AgentMessage {
                    from: "harness".into(),
                    to: "root".into(),
                    text: format!("queued: {harness_name} cannot take input mid-turn"),
                    breadcrumb: self.control.breadcrumb("root"),
                });
            } else if class == QueueClass::Steer && has_attachments {
                self.control.emit(EngineEvent::AgentMessage {
                    from: "harness".into(),
                    to: "root".into(),
                    text: format!("queued: {harness_name} delivers attachments at turn end"),
                    breadcrumb: self.control.breadcrumb("root"),
                });
            }
        }
        self.control.changed.notify_waiters();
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
        if agent == "root"
            && let Some((_, supports_live_steer)) = self.control.root_harness_supports_live_steer()
            && !supports_live_steer
        {
            return if default == QueueClass::Steer {
                QueueClass::NextTurn
            } else {
                default
            };
        }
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
    /// A permanent mail-start refusal, cleared by explicit retry or parent continuation.
    pub fn mail_refusal(&self, agent: &str) -> Option<String> {
        let agent = self
            .resolve_agent_id(agent)
            .unwrap_or_else(|_| agent.into());
        self.control.queue.lock().unwrap().refusal(&agent)
    }
    pub fn queued_messages(&self, agent: &str) -> Vec<QueuedMessage> {
        let agent = self
            .resolve_agent_id(agent)
            .unwrap_or_else(|_| agent.into());
        self.control.queue.lock().unwrap().messages(&agent)
    }
    pub fn reclassify(&self, id: u64, class: QueueClass) -> Result<(), EngineError> {
        self.control.check_owner()?;
        let external_root_steer = self.control.root_harness_supports_live_steer();
        let mut queue = self.control.queue.lock().unwrap();
        let agent = queue.reclassify(id, class, |agent| {
            if agent == "root"
                && class == QueueClass::Steer
                && let Some((ref harness, false)) = external_root_steer
            {
                return Err(EngineError::bad(format!(
                    "{harness} cannot take input mid-turn; use next turn or interrupt"
                )));
            }
            if let Some(target) = self.control.journal.lock().unwrap().agents.get(agent) {
                refuse_stopped(agent, &target.status)?;
            }
            Ok(())
        })?;
        queue.request_continuation(&agent);
        drop(queue);
        if agent == "root" && class == QueueClass::Interrupt {
            self.control.pause_goal("user")?;
        }
        if class != QueueClass::NextTurn {
            self.resume_discussion(&agent);
        }
        self.control.resume_for_mail(Some(&agent));
        self.control.queue_changed();
        self.control.changed.notify_waiters();
        self.wake_queue_turn();
        Ok(())
    }
    pub fn is_queued_message_admitted(&self, id: u64) -> bool {
        self.control.queue.lock().unwrap().is_admitted(id)
    }
    pub fn unqueue(&self, id: u64) -> Result<Option<(QueuedMessage, usize)>, EngineError> {
        self.unqueue_inner(id, false)
    }
    /// Atomically remove a queued message for editing, rejecting both `InFlight`
    /// and already-admitted (`words_already_committed`) entries under the same
    /// queue lock so cancelling an edit can never duplicate admitted `UserWords`.
    pub fn unqueue_for_edit(&self, id: u64) -> Result<Option<(QueuedMessage, usize)>, EngineError> {
        self.unqueue_inner(id, true)
    }
    fn unqueue_inner(
        &self,
        id: u64,
        reject_admitted: bool,
    ) -> Result<Option<(QueuedMessage, usize)>, EngineError> {
        self.control.check_owner()?;
        let mut queue = self.control.queue.lock().unwrap();
        let removed = queue.remove_with(id, reject_admitted, |pending_sid| {
            if let Some(sid) = pending_sid {
                self.control.commit(
                    "root",
                    HistoryEvent::RootSteer {
                        steer_id: sid.to_owned(),
                        status: RootSteerStatus::ResolvedDismiss,
                        text: String::new(),
                        harness: String::new(),
                        reason: Some("removed from queue by user".into()),
                    },
                )?;
            }
            Ok(())
        })?;
        drop(queue);
        if removed.is_some() {
            self.control.queue_changed();
        }
        Ok(removed)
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
            queue.hold_compaction(focus, model)?;
        }
        self.control.changed.notify_waiters();
        self.wake_queue_turn();
        // Under the queue's lock, so that it cannot be reported after its start.
        let queue = self.control.queue.lock().unwrap();
        let compaction = queue.pending_compaction();
        let started = compaction.is_none();
        if let Some(compaction) = compaction {
            self.control
                .emit(EngineEvent::CompactionQueued { compaction });
        }
        Ok(started)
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
        let model = self.control.queue.lock().unwrap().switching_model();
        if let Some(model) = model
            && done
            && !cancel.is_cancelled()
        {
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
        self.control.queue.lock().unwrap().switched_model();
    }
}
impl Control {
    /// Queue -> journal, then queue -> runtime. The runner publishes its result before this
    /// check; enqueue and the final kick therefore cannot both miss the mail.
    /// Scan all recipients so a freed child slot retries capacity refusals too.
    pub(crate) fn resume_for_mail(self: &Arc<Self>, only: Option<&str>) {
        let mut work = self.title_work.lock().unwrap();
        if work.closing || work.cancel.is_cancelled() {
            return;
        }
        let children_epoch = self.current_children_cancel();
        let mut queue = self.queue.lock().unwrap();
        let candidates = {
            let j = self.journal.lock().unwrap();
            if children_epoch.is_cancelled()
                || !j
                    .indeterminate_steers(|sid| queue.is_steer_in_flight(sid))
                    .is_empty()
            {
                return;
            }
            j.agents
                .values()
                .filter(|agent| {
                    agent.parent_id.is_some() && matches!(agent.status.as_str(), "done" | "failed")
                })
                .map(|agent| agent.agent_id.clone())
                .collect::<BTreeSet<_>>()
        };
        let reserved = queue.reserve_continuations(only, |id| {
            candidates.contains(id) && self.runtime.result_published(id)
        });
        let Some((resume, ready)) = reserved else {
            return;
        };
        work.tasks.retain(|task| !task.is_finished());
        for id in ready {
            let resume = resume.clone();
            let control = self.clone();
            let cancel = work.cancel.child_token();
            let epoch = children_epoch.clone();
            work.tasks.push(tokio::spawn(async move {
                let _epoch_link = epoch.link(&cancel);
                let is_external_role = {
                    let j = control.journal.lock().unwrap();
                    j.agents.get(&id).is_some_and(|a| {
                        !matches!(a.agent.as_str(), "build" | "plan" | "explore" | "root")
                    })
                };
                let result = if control.external_harnesses.get_entry(&id).is_some()
                    || is_external_role
                {
                    let mut ext_res = Ok(());
                    let mut delivered_any = false;
                    loop {
                        // Extract owned snapshot BEFORE acquiring/calling anything else so
                        // the queue mutex guard is never held across delivery or removal.
                        let next_hb = control.queue.lock().unwrap().peek_heartbeat_mail(&id);
                        let Some((entry_id, text, hb_id, goal_gen)) = next_hb else {
                            break;
                        };
                        match control.deliver_external_harness_heartbeat(&id, text, hb_id, goal_gen)
                        {
                            Ok(true) => {
                                control.queue.lock().unwrap().remove_mail_by_id(entry_id);
                                delivered_any = true;
                            }
                            Ok(false) => {
                                control.queue.lock().unwrap().remove_mail_by_id(entry_id);
                                ext_res = Err(EngineError::bad(format!(
                                    "external harness child {id} is no longer active"
                                )));
                                break;
                            }
                            Err(err) => {
                                if !err.retryable && err.kind != ErrorKind::Unavailable {
                                    control.queue.lock().unwrap().remove_mail_by_id(entry_id);
                                }
                                ext_res = Err(err);
                                break;
                            }
                        }
                    }
                    // If non-heartbeat entries remain in the native mail queue for an
                    // external harness child without progress, refuse them permanently
                    // rather than spinning in a zero-delay `resume_for_mail` loop.
                    if ext_res.is_ok()
                        && !delivered_any
                        && control.queue.lock().unwrap().has_mail(&id, true)
                    {
                        ext_res = Err(EngineError::bad(format!(
                            "external harness child {id} cannot consume queued native mail"
                        )));
                    }
                    ext_res
                } else {
                    resume(id.clone(), cancel.clone()).await
                };
                #[cfg(test)]
                control.mail_pause(&id, "attempted").await;
                // Epoch-pause or turn cancellation defers child mail instead of
                // permanently refusing the recipient or ending its heartbeats.
                let deferred_by_pause = cancel.is_cancelled()
                    || epoch.is_cancelled()
                    || result
                        .as_ref()
                        .is_err_and(|e| e.kind == ErrorKind::Unavailable && !e.retryable);
                let refusal = if deferred_by_pause {
                    None
                } else {
                    result
                        .as_ref()
                        .err()
                        .filter(|e| !e.retryable)
                        .map(ToString::to_string)
                };
                let retry = control
                    .queue
                    .lock()
                    .unwrap()
                    .finish_continuation(&id, refusal);
                control.queue_changed();
                let succeeded = result.is_ok();
                if let Err(error) = &result
                    && !retry
                    && !deferred_by_pause
                {
                    control.emit_for(&id, EngineEvent::Error { error: EngineError::bad(format!(
                        "Could not start {id}'s next turn: {error}; the message is still queued"
                    )) });
                    // Only route to parent/inbox fallback on permanent (non-retryable) failures;
                    // retryable capacity failures keep pending mail queued for retry.
                    if !error.retryable {
                        control.fallback_pending_user_queue_deliveries(&id);
                        control.end_agent_heartbeats(
                            &id,
                            HeartbeatStatus::Ended,
                            "agent not resumable",
                        );
                    }
                }
                if succeeded
                    || retry
                    || (deferred_by_pause
                        && !control.health_cancel.is_cancelled()
                        && !control.has_indeterminate_steers())
                {
                    // Also covers a very short run finishing before pending clears,
                    // or `/steer` resolving while this epoch-cancelled continuation
                    // was still unwinding.
                    control.resume_for_mail(Some(&id));
                }
            }));
        }
    }
    pub(crate) fn refuse_mail(self: &Arc<Self>, id: &str, error: &EngineError) {
        self.emit_for(
            id,
            EngineEvent::Error {
                error: EngineError::bad(format!(
                    "Could not start {id}'s next turn: {error}; the message is still queued"
                )),
            },
        );
        self.queue_changed();
        if !error.retryable {
            self.fallback_pending_user_queue_deliveries(id);
            self.end_agent_heartbeats(id, HeartbeatStatus::Ended, "agent not resumable");
        }
    }
    pub(crate) fn mail_pending(&self) -> bool {
        self.queue.lock().unwrap().mail_pending()
    }
    pub(crate) fn compaction_queued(&self) -> bool {
        self.queue.lock().unwrap().has_compaction()
    }
    pub(crate) fn drop_compaction(&self) -> bool {
        let mut queue = self.queue.lock().unwrap();
        if !queue
            .drop_compaction(|compaction| self.emit(EngineEvent::CompactionDropped { compaction }))
        {
            return false;
        }
        drop(queue);
        self.changed.notify_waiters();
        true
    }
    /// Takes the queued compaction for the turn that starts now.
    fn start_compaction(&self) -> Option<QueuedCompaction> {
        let mut queue = self.queue.lock().unwrap();
        let compaction = queue.start_compaction()?;
        self.emit(EngineEvent::CompactionStarted {
            compaction: compaction.clone(),
        });
        Some(compaction)
    }
    /// Reconstruct durable `Refused` / `ResolvedResend` root steers awaiting
    /// next-turn delivery when opening/resuming a session.
    pub(crate) fn restore_pending_root_steers(&self) {
        let mut queue = self.queue.lock().unwrap();
        let pending = {
            let j = self.journal.lock().unwrap();
            if j.read_only {
                return;
            }
            j.pending_root_steer_deliveries()
        };
        if pending.is_empty() {
            return;
        }
        for (steer_id, text) in pending {
            queue.push_root_pending_delivery(text, steer_id, false);
        }
        queue.request_continuation("root");
    }
    pub(crate) fn indeterminate_steers(&self) -> Vec<IndeterminateSteer> {
        let queue = self.queue.lock().unwrap();
        let j = self.journal.lock().unwrap();
        j.indeterminate_steers(|sid| queue.is_steer_in_flight(sid))
    }
    pub(crate) fn has_indeterminate_steers(&self) -> bool {
        !self.indeterminate_steers().is_empty()
    }
    /// Takes what an idle root does next: the compaction, then messages, then its goal.
    /// Pauses automatic queued/goal follow-ups while an indeterminate live steer
    /// awaits explicit user resolution.
    pub(crate) fn take_waiting(&self, goal: bool) -> Option<crate::Action> {
        if self.has_indeterminate_steers() {
            return None;
        }
        if let Some(compaction) = self.start_compaction() {
            return Some(crate::Action::Compact(compaction.focus));
        }
        if self.has_queued("root", true) {
            return Some(crate::Action::Queued);
        }
        ((goal && self.goal_state().is_some_and(|g| g.executing())) || self.unpark_goal())
            .then_some(crate::Action::GoalContinue)
    }
    /// Whether [`Self::take_waiting`] has something.
    pub(crate) fn work_waits(&self, goal: bool) -> bool {
        if self.has_indeterminate_steers() {
            return false;
        }
        self.compaction_queued()
            || self.has_queued("root", true)
            || (goal && self.goal_state().is_some_and(|g| g.executing()))
            || self.goal_parked()
    }
    /// Runs `commit` for a selected model; it replaces the switch a compaction would make.
    /// As that `switch` itself, only while nothing has replaced it.
    pub(crate) fn choose_model(
        &self,
        switch: bool,
        commit: impl FnOnce() -> Result<(), EngineError>,
    ) -> Result<(), EngineError> {
        self.queue.lock().unwrap().choose_model(switch, commit)
    }
    pub(crate) fn queue_changed(&self) {
        self.emit(EngineEvent::QueueChanged);
        self.changed.notify_waiters();
    }
    pub(crate) fn has_queued(&self, agent: &str, next_turn: bool) -> bool {
        self.queue.lock().unwrap().has_mail(agent, next_turn)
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
        self.queue.lock().unwrap().has_interrupt(agent)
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
        let since = self.queue.lock().unwrap().steering_since(agent);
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
    /// Normal boundaries return readiness (root compaction goes first); mail startup
    /// returns whether input was delivered, checking cancellation at each journal append.
    pub(crate) fn deliver_queue(
        self: &Arc<Self>,
        agent: &str,
        next_turn: bool,
        cancel: Option<&CancellationToken>,
        prepare: impl FnOnce() -> Result<(), EngineError>,
    ) -> Result<bool, EngineError> {
        let mut queue = self.queue.lock().unwrap();
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Ok(false);
        }
        if agent == "root" && next_turn && queue.has_compaction() {
            return Ok(false);
        }
        let mut user_delivered = 0usize;
        let mut delivered_source_ids: Vec<String> = Vec::new();
        let (total, delivered, dropped_stale, result) = queue.deliver(
            agent,
            next_turn,
            cancel.is_some(),
            prepare,
            |m,
             mail_from,
             source_item_id,
             heartbeat_meta,
             words_already_committed,
             pending_delivery_steer_id| {
                if let Some((hb_id, goal_generation)) = heartbeat_meta {
                    return self.commit_heartbeat_mail_guarded(
                        agent,
                        mail_from.unwrap_or("jobs"),
                        m.text.clone(),
                        hb_id,
                        goal_generation,
                        cancel,
                    );
                }
                if let Some(from) = mail_from {
                    // Untrusted system/job mail: commit as HistoryEvent::Message with words = None.
                    // Never promote to HistoryEvent::User / UserWords / user_spoke().
                    self.commit_typed_guarded(
                        agent,
                        HistoryEvent::Message {
                            from: from.to_owned(),
                            to: agent.into(),
                            text: m.text.clone(),
                        },
                        None,
                        cancel,
                    )?;
                    if let Some(item_id) = source_item_id {
                        delivered_source_ids.push(item_id.to_owned());
                    }
                    return Ok(true);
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
                // Skip re-recording `UserWords` when pre-dispatch steer admission already
                // committed them durably. If this entry represents a durable `Refused` or
                // `ResolvedResend` steer, mark it `Delivered` atomically on the exact same
                // JSONL record so crash recovery can never split User from Delivered.
                if let Some(sid) = pending_delivery_steer_id {
                    self.commit_with_transition_guarded(
                        agent,
                        HistoryEvent::User {
                            text: m.text.clone(),
                            attachments: m.attachments.clone(),
                        },
                        None,
                        Some(RootSteerTransition {
                            steer_id: sid.to_owned(),
                            status: RootSteerStatus::Delivered,
                            reason: None,
                        }),
                        cancel,
                    )?;
                } else {
                    let words = if words_already_committed {
                        None
                    } else {
                        Some(crate::user_words::typed(&m.text).unwrap_or_default())
                    };
                    self.commit_typed_guarded(
                        agent,
                        HistoryEvent::User {
                            text: m.text.clone(),
                            attachments: m.attachments.clone(),
                        },
                        words,
                        cancel,
                    )?;
                    if !words_already_committed {
                        user_delivered += 1;
                    }
                }
                self.emit(EngineEvent::QueuedMessageDelivered { message: m.clone() });
                Ok(true)
            },
        );
        let partial = cancel.is_some() && delivered > 0 && result.is_err();
        drop(queue);
        for item_id in delivered_source_ids {
            self.ack_user_queue_delivery(agent, &item_id);
        }
        if delivered > 0 || dropped_stale > 0 {
            self.queue_changed();
        }
        if user_delivered > 0 {
            self.user_spoke();
        }
        if partial {
            self.emit_for(agent, EngineEvent::Error {
                error: EngineError::bad(format!(
                    "{agent}: {delivered} of {total} messages delivered: {}; the rest stay queued",
                    result.unwrap_err()
                )),
            });
            return Ok(true);
        }
        result.map(|changed| changed || cancel.is_none())
    }
}
fn refuse_stopped(agent: &str, status: &str) -> Result<(), EngineError> {
    if status == "killed" {
        return Err(EngineError::bad(format!(
            "{agent} was stopped and cannot take messages; ask its parent to start a new task"
        )));
    }
    Ok(())
}
impl State {
    pub(crate) fn deliver_mail(&self, cancel: &CancellationToken) -> Result<bool, EngineError> {
        self.control
            .deliver_queue(&self.agent_id, true, Some(cancel), || {
                self.pair_interrupted_calls()
            })
    }
    pub(crate) fn deliver_queue(&self, next_turn: bool) -> Result<bool, EngineError> {
        self.control
            .deliver_queue(&self.agent_id, next_turn, None, || Ok(()))
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct FinishPause {
    pub(crate) entered: tokio::sync::Notify,
    pub(crate) release: tokio::sync::Notify,
}
#[cfg(test)]
impl Control {
    pub(crate) fn pause_mail_finish(&self, id: &str) -> Arc<FinishPause> {
        self.pause_mail(id, "finish")
    }
    pub(crate) async fn mail_finish_pause(&self, id: &str) {
        self.mail_pause(id, "finish").await;
    }
    pub(crate) fn pause_mail(&self, id: &str, phase: &'static str) -> Arc<FinishPause> {
        self.queue.lock().unwrap().pause_finish(id, phase)
    }
    pub(crate) async fn mail_pause(&self, id: &str, phase: &'static str) {
        let pause = self.queue.lock().unwrap().take_finish_pause(id, phase);
        if let Some(pause) = pause {
            pause.entered.notify_one();
            pause.release.notified().await;
        }
    }
}
