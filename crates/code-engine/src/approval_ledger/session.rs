//! The ledgers as one session has them: its own rules, rebuilt from its journal,
//! and the project and global rules as last loaded.
use super::{
    Action, ENDED_KEPT, Kind, LedgerChange, LedgerEntry, LedgerRequest, Level, Levels,
    SESSION_PERMISSIONS, Step,
};
use crate::user_words::UserWords;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) const REVOKED: &str = "revoked by the user";
const UNREAD: &str = "a later message could not be read";
const REVOKED_SINCE: &str = "the user revoked a permission after this message was sent";
const EVICTED: &str = "too many newer permissions";
const DECLINED: &str = "the user kept the restriction it would lift";

/// How a message of the user's is shown where the ledger decides.
#[derive(Debug, PartialEq)]
pub(crate) enum Shown {
    Whole,
    /// A rule written from it ended: its words count for nothing.
    Withdrawn,
    /// It could not be written: kept whole, it allows nothing.
    Unread,
    /// It allowed something for one time, maybe used.
    Once {
        used: bool,
    },
    /// A permission from it would lift a broader restriction and waits for the
    /// user: until they confirm, the restriction holds.
    Awaiting,
    /// The ledger may miss what it says: it is kept whole as a restriction, and
    /// allows nothing by itself.
    KeptWhole,
}

#[derive(Default)]
pub(crate) struct Ledger {
    /// The session's entries, with those that ended, oldest first.
    entries: Vec<LedgerEntry>,
    /// Messages not written yet, oldest first.
    waiting: Vec<UserWords>,
    /// Messages written, or kept whole.
    written: BTreeSet<String>,
    /// Messages whose words no longer count: a rule from them ended.
    withdrawn: BTreeSet<String>,
    /// Messages withdrawn since the engine last asked: the stored rules from them
    /// must forget their words.
    newly_withdrawn: Vec<(String, String)>,
    /// The stored copies of rules kept at a broader level, with their messages:
    /// kept when entries are pruned.
    kept: BTreeMap<String, (String, String)>,
    /// Messages kept whole because they could not be written.
    unread: BTreeSet<String>,
    /// Messages also kept whole because the ledger may miss what they say.
    kept_whole: BTreeSet<String>,
    /// Where in the journal the user last revoked a permission.
    revoked: u64,
    /// Messages that allowed something for one time, and whether an action used
    /// it: kept when their entries are pruned.
    once: BTreeMap<String, bool>,
    /// The one-time permissions actions used, oldest use first.
    uses: Vec<String>,
    /// Requests the user has not answered.
    requests: BTreeMap<String, LedgerRequest>,
    levels: Levels,
    /// Counts changes of what reviews see.
    version: u64,
}
impl Ledger {
    pub fn said(&mut self, words: &UserWords) {
        self.waiting.push(words.clone());
    }
    /// The project and global rules, as just loaded. `None` if nothing changed;
    /// else why a level newly cannot be read, if one newly cannot.
    pub fn set_levels(&mut self, levels: Levels) -> Option<Option<String>> {
        let same = levels == self.levels;
        let was = self.levels.error().map(str::to_owned);
        let error = levels
            .error()
            .map(str::to_owned)
            .filter(|e| was.as_ref() != Some(e));
        self.levels = levels;
        if !self.kept_ended() && same {
            return None;
        }
        self.version += 1;
        Some(error)
    }
    /// Session rules whose stored copy ended, wherever it was ended, or is gone:
    /// they end too, and their words no longer count. Not while a level cannot be
    /// read: then nothing of it is known.
    fn kept_ended(&mut self) -> bool {
        if self.levels.error().is_some() {
            return false;
        }
        let gone: Vec<(String, (String, String))> = self
            .kept
            .iter()
            .filter(|(id, _)| !self.levels.entries().any(|e| &e.id == *id && e.live()))
            .map(|(id, from)| (id.clone(), from.clone()))
            .collect();
        let mut changed = false;
        for (id, (session, message)) in gone {
            changed |= self.withdraw(&session, &message);
            // A copy that still holds here, as one that lifts for this session.
            let copy = self
                .entries
                .iter()
                .position(|e| e.kept.as_deref() == Some(id.as_str()) && e.live());
            if let Some(at) = copy {
                self.end(at, "the rule kept from it ended");
                changed = true;
            }
        }
        changed
    }
    /// The words of `message`, which the user sent in `session`, no longer count.
    /// Whether they counted until now.
    fn withdraw(&mut self, session: &str, message: &str) -> bool {
        let fresh = self.withdrawn.insert(message.into());
        if fresh {
            self.newly_withdrawn.push((session.into(), message.into()));
        }
        fresh
    }
    /// Hands `forget` each message withdrawn since the last call, with the
    /// session it was sent in: the stored rules from it must forget its words.
    pub fn forget_withdrawn(&mut self, forget: impl FnOnce(&[(String, String)])) {
        let gone = std::mem::take(&mut self.newly_withdrawn);
        if !gone.is_empty() {
            forget(&gone);
        }
    }
    /// Hands `messages` out again: the stored rules could not forget them.
    pub fn withdrawn_again(&mut self, messages: Vec<(String, String)>) {
        self.newly_withdrawn.extend(messages);
    }
    /// Why the project or the global rules cannot be read, if one cannot.
    pub fn error(&self) -> Option<&str> {
        self.levels.error()
    }
    /// `at`: the change's place in the journal and the session it was recorded
    /// in; `own`: this session.
    pub fn apply(&mut self, change: &LedgerChange, (at, session): (u64, &str), own: &str) {
        match change {
            LedgerChange::Read { message, entries } => {
                if self.take(message).is_none() {
                    return;
                }
                for entry in entries.iter().filter_map(|e| e.rule(session)) {
                    self.add(entry);
                }
            }
            LedgerChange::Unread { entry } => {
                if let Some(entry) = entry.rule(session) {
                    self.unwritten(entry);
                }
            }
            LedgerChange::Unwritten { entry } => self.unwritten(entry.clone()),
            LedgerChange::Written { message, steps } => {
                let Some(words) = self.take(message) else {
                    return;
                };
                // Its own changes first: one may replace a one-time permission that
                // the message then would have ended.
                for step in steps {
                    self.step(step);
                }
                if let Some(words) = words {
                    self.expire_once(&words.agent, words.sequence);
                }
            }
            LedgerChange::Revoked {
                id,
                restriction,
                quote,
                agent,
            } => self.revoked_quote(id, *restriction, quote, agent, at),
            LedgerChange::Revoke { entry } => self.revoked(entry, at),
            LedgerChange::Used { ids, tool, .. } => {
                for entry in self.entries.iter_mut().filter(|e| ids.contains(&e.id)) {
                    entry.ended = Some("used".into());
                    entry.used = Some(tool.clone());
                    self.uses.push(entry.id.clone());
                    self.once.insert(entry.source.message.clone(), true);
                }
            }
            LedgerChange::Resolved {
                request,
                approved,
                kept,
                ..
            } => {
                if let Some(request) = self.requests.remove(request) {
                    // A lift holds for the session it was approved in, not a fork.
                    let here = session == own;
                    self.resolved(&request, *approved, kept.as_deref(), here);
                }
            }
        }
        self.evict();
        self.prune();
        self.version += 1;
    }
    /// Takes `message` off the waiting list, with its words if it was waiting;
    /// `None` if it was written before.
    fn take(&mut self, message: &str) -> Option<Option<UserWords>> {
        let at = self.waiting.iter().position(|w| w.message == message);
        let words = at.map(|at| self.waiting.remove(at));
        self.written.insert(message.into()).then_some(words)
    }
    /// The user wrote to `agent` again: what it was allowed for one time ends.
    fn expire_once(&mut self, agent: &str, sequence: u64) {
        let expired: Vec<usize> = (0..self.entries.len())
            .filter(|&i| {
                let e = &self.entries[i];
                e.once && e.live() && e.source.agent == agent && e.source.sequence < sequence
            })
            .collect();
        for at in expired {
            self.end(at, "for one time: the user wrote to the agent again");
        }
    }
    fn step(&mut self, step: &Step) {
        match step {
            Step::Add { entry } if entry.level == Level::Session => self.add(entry.clone()),
            Step::Update { id, entry } => {
                // Revoked meanwhile: the user's word stands.
                let Some(old) = self.entries.iter().position(|e| &e.id == id && e.live()) else {
                    return;
                };
                self.end(old, "updated");
                self.add(entry.clone());
            }
            Step::Remove {
                id,
                level: Level::Session,
                reason,
            } => {
                if let Some(at) = self.entries.iter().position(|e| &e.id == id && e.live()) {
                    self.end(at, &format!("removed: {reason}"));
                }
            }
            Step::Request { request } => {
                self.requests.insert(request.id.clone(), request.clone());
            }
            _ => {}
        }
    }
    fn add(&mut self, mut entry: LedgerEntry) {
        // Sent before the user revoked a permission, written after: what it
        // allows may be what they took back.
        if entry.kind == Kind::Permission && entry.live() && self.revoked > entry.source.sequence {
            entry.ended = Some(REVOKED_SINCE.into());
            self.withdraw(&entry.source.session, &entry.source.message);
        }
        if entry.once {
            self.once
                .entry(entry.source.message.clone())
                .or_insert(false);
        }
        if matches!(entry.origin, super::Origin::Coverage { .. }) {
            self.kept_whole.insert(entry.source.message.clone());
        }
        self.entries.push(entry);
    }
    /// Ends the entry at `at`; its message's words no longer count.
    fn end(&mut self, at: usize, why: &str) {
        let entry = &mut self.entries[at];
        entry.ended = Some(why.into());
        let (session, message, id) = (
            entry.source.session.clone(),
            entry.source.message.clone(),
            entry.id.clone(),
        );
        self.withdraw(&session, &message);
        // A request about it has nothing left to ask.
        self.requests
            .retain(|_, r| r.entry.as_deref() != Some(id.as_str()));
    }
    fn unwritten(&mut self, entry: LedgerEntry) {
        self.take(&entry.source.message);
        self.expire_once(&entry.source.agent, entry.source.sequence);
        // It may have withdrawn anything allowed before it.
        let before: Vec<usize> = (0..self.entries.len())
            .filter(|&i| {
                let e = &self.entries[i];
                e.kind == Kind::Permission && e.live() && e.source.sequence < entry.source.sequence
            })
            .collect();
        for at in before {
            self.end(at, UNREAD);
        }
        self.unread.insert(entry.source.message.clone());
        self.entries.push(entry);
    }
    /// The user ended `entry`: also where this session never wrote it, as in a
    /// fork that starts before it was, its words count for nothing and what it
    /// allowed is reminded of as ended.
    fn revoked(&mut self, entry: &LedgerEntry, at: u64) {
        self.withdraw(&entry.source.session, &entry.source.message);
        if entry.level != Level::Session {
            if entry.kind == Kind::Permission {
                self.revoked = self.revoked.max(at);
            }
            return;
        }
        if !self.entries.iter().any(|e| e.id == entry.id) {
            self.entries.push(LedgerEntry {
                ended: Some(REVOKED.into()),
                ..entry.clone()
            });
        }
        self.revoke(&entry.id, at);
    }
    fn revoke(&mut self, id: &str, at: u64) {
        let found = self.entries.iter().position(|e| e.id == id);
        // A revocation of an entry not written here, as in a fork that starts before
        // it was, may still be of a permission.
        if found.is_none_or(|at| self.entries[at].kind == Kind::Permission) {
            self.revoked = self.revoked.max(at);
        }
        if let Some(found) = found.filter(|&at| self.entries[at].live()) {
            self.end(found, REVOKED);
        }
    }
    /// Sessions from before rules: the user ended the entry `id`, a passage. Its
    /// words then counted in no message sent before: as a permission to no agent,
    /// as a restriction to the agent it was said to.
    fn revoked_quote(&mut self, id: &str, restriction: bool, quote: &str, agent: &str, at: u64) {
        let kind = if restriction {
            Kind::Restriction
        } else {
            Kind::Permission
        };
        let same: Vec<usize> = (0..self.entries.len())
            .filter(|&i| {
                let e = &self.entries[i];
                let old = matches!(
                    e.origin,
                    super::Origin::Quoted | super::Origin::Unread { .. }
                );
                // A message kept whole lifted what each of its passages ruled out.
                let passage =
                    restriction && super::legacy::passages(quote).contains(&e.summary.as_str());
                let quoted = old && (e.summary == quote || passage);
                let to = !restriction || e.source.agent == agent;
                e.live() && e.kind == kind && quoted && to && e.source.sequence <= at
            })
            .collect();
        for i in same {
            self.end(i, REVOKED);
        }
        self.revoke(id, at);
    }
    fn resolved(
        &mut self,
        request: &LedgerRequest,
        approved: bool,
        kept: Option<&str>,
        here: bool,
    ) {
        let Some(at) = request
            .entry
            .as_ref()
            .and_then(|id| self.entries.iter().position(|e| &e.id == id && e.live()))
        else {
            return;
        };
        let waits = self.entries[at].awaiting.as_deref() == Some(request.id.as_str());
        match (request.action, approved) {
            (Action::Elevate, true) => {
                if let Some(kept) = kept {
                    let source = &self.entries[at].source;
                    let from = (source.session.clone(), source.message.clone());
                    self.kept.insert(kept.into(), from);
                }
                let entry = &mut self.entries[at];
                entry.kept = kept.map(str::to_owned);
                // The stored copy carries it on, unless it holds what only this
                // session has: a restriction it lifts, or one it waits to lift.
                if entry.lifts.is_empty() && entry.awaiting.is_none() {
                    let level = request.level.name();
                    entry.ended = Some(format!("kept at the {level} level"));
                }
            }
            (Action::Lift, true) if waits && here => {
                let entry = &mut self.entries[at];
                entry.awaiting = None;
                entry.lifts = request.lifts.iter().map(|l| l.id.clone()).collect();
            }
            (Action::Lift, true) if waits => self.end(at, "lifted in another session"),
            (_, false) if waits => self.end(at, DECLINED),
            _ => {}
        }
    }
    /// Ends the oldest standing permissions beyond the cap.
    fn evict(&mut self) {
        let standing = |e: &LedgerEntry| e.allows() && !e.once;
        let live = self.entries.iter().filter(|e| standing(e)).count();
        let over = live.saturating_sub(SESSION_PERMISSIONS);
        let oldest: Vec<usize> = (0..self.entries.len())
            .filter(|&i| standing(&self.entries[i]))
            .take(over)
            .collect();
        for at in oldest {
            self.end(at, EVICTED);
        }
    }
    /// Forgets the oldest ended entries beyond what is kept.
    fn prune(&mut self) {
        let ended = self.entries.iter().filter(|e| !e.live()).count();
        let mut over = ended.saturating_sub(ENDED_KEPT);
        self.entries.retain(|e| {
            let drop = over > 0 && !e.live();
            over -= usize::from(drop);
            !drop
        });
    }
    /// The oldest message not written yet.
    pub fn next(&self) -> Option<&UserWords> {
        self.waiting.first()
    }
    /// Collect the newest unread user messages in chronological order within
    /// `max_bytes`, truncating an oversized single message and reporting whether
    /// any content or older unread messages were omitted.
    pub fn unread_tail_bounded(
        &self,
        max_bytes: usize,
        format: impl Fn(&UserWords) -> String,
    ) -> (Vec<String>, bool) {
        let mut kept = Vec::new();
        let mut total = 0usize;
        let mut truncated = false;
        for words in self.waiting.iter().rev() {
            let formatted = format(words);
            if kept.is_empty() && formatted.len() > max_bytes {
                let mut end = max_bytes;
                while end > 0 && !formatted.is_char_boundary(end) {
                    end -= 1;
                }
                kept.push(format!("{}…", &formatted[..end]));
                truncated = true;
                break;
            }
            if total + formatted.len() > max_bytes {
                truncated = true;
                break;
            }
            total += formatted.len();
            kept.push(formatted);
        }
        kept.reverse();
        (kept, truncated)
    }
    pub fn changes(&self) -> u64 {
        self.version
    }
    /// The rules of every level, with those that ended: the session's, then the
    /// project's and the global ones.
    pub fn all(&self) -> Vec<LedgerEntry> {
        let stored = self.levels.entries();
        self.entries.iter().chain(stored).cloned().collect()
    }
    /// The live session rule `id`.
    pub fn session_rule(&self, id: &str) -> Option<&LedgerEntry> {
        self.entries.iter().find(|e| e.id == id && e.live())
    }
    /// What the user typed in the message `message` of `session`, as a stored
    /// rule from it keeps it.
    pub fn stored_words(&self, session: &str, message: &str) -> Option<String> {
        if self.stored_withdrawn(session, message) {
            return None;
        }
        self.levels.entries().find_map(|e| {
            let source = &e.source;
            let words = source.session == session && source.message == message;
            (words && !source.withdrawn)
                .then(|| source.typed.clone())
                .flatten()
        })
    }
    /// Whether a stored rule from the message `message` of `session` marks its
    /// words withdrawn.
    pub fn stored_withdrawn(&self, session: &str, message: &str) -> bool {
        let from = |e: &&LedgerEntry| e.source.session == session && e.source.message == message;
        self.levels
            .entries()
            .filter(from)
            .any(|e| e.source.withdrawn)
    }
    /// What a review of `agent` sees, with the one-time permissions it may use.
    pub fn context(
        &self,
        agent: &str,
        once: &[&LedgerEntry],
    ) -> Result<serde_json::Value, super::LedgerError> {
        super::context::context(
            &self.entries,
            &self.levels,
            agent,
            once,
            self.used_by(agent),
        )
    }
    pub fn requests(&self) -> impl Iterator<Item = &LedgerRequest> {
        self.requests.values()
    }
    pub fn request(&self, id: &str) -> Option<&LedgerRequest> {
        self.requests.get(id)
    }
    /// How the message `message` is shown.
    pub fn shown(&self, message: &str) -> Shown {
        // A rule kept from it at a broader level that ended, or whose words were
        // withdrawn, wherever that happened.
        let stored = self
            .levels
            .entries()
            .any(|e| e.source.message == message && (!e.live() || e.source.withdrawn));
        if stored || self.withdrawn.contains(message) {
            return Shown::Withdrawn;
        }
        if self.unread.contains(message) {
            return Shown::Unread;
        }
        if self.kept_whole.contains(message) {
            return Shown::KeptWhole;
        }
        let from = |e: &&LedgerEntry| e.source.message == message && e.live();
        if self
            .entries
            .iter()
            .filter(from)
            .any(|e| e.awaiting.is_some())
        {
            return Shown::Awaiting;
        }
        match self.once.get(message) {
            Some(used) => Shown::Once { used: *used },
            None => Shown::Whole,
        }
    }
    /// Whether a rule of any level is live: then a verdict may rest on what the
    /// user said about one agent, file or occasion, and none is shared.
    pub fn speaks(&self) -> bool {
        self.live().next().is_some()
    }
    /// The one-time permissions `agent` may still use, as far as the ledger knows.
    pub fn once_for<'a>(&'a self, agent: &str) -> impl Iterator<Item = &'a LedgerEntry> + use<'a> {
        let agent = agent.to_owned();
        self.entries
            .iter()
            .filter(move |e| e.once && e.allows() && e.source.agent == agent)
    }
    /// The ids of the live permissions that are not for one time, at every level.
    pub fn standing(&self) -> Vec<String> {
        let stored = self.levels.entries();
        let all = self.entries.iter().chain(stored);
        all.filter(|e| e.allows() && !e.once)
            .map(|e| e.id.clone())
            .collect()
    }
    /// The used one-time permissions of `agent`, newest use first.
    fn used_by<'a>(&'a self, agent: &'a str) -> impl Iterator<Item = &'a LedgerEntry> {
        let uses = self.uses.iter().rev();
        uses.filter_map(move |id| {
            self.entries
                .iter()
                .find(|e| &e.id == id && e.source.agent == agent)
        })
    }
    /// The live entries at every level, as they stand.
    pub fn live(&self) -> impl Iterator<Item = &LedgerEntry> {
        let stored = self.levels.entries();
        self.entries.iter().chain(stored).filter(|e| e.live())
    }
}
#[cfg(test)]
#[path = "tests/session.rs"]
mod tests;
