//! FIFO slots for model calls. An agent holds one from just before a request until
//! its stream ends, never while it runs tools, and yields to constrained children
//! and short calls. Cancellation drops every reservation.
//!
//! An agent waits for the safety review of its own call, so a review must not
//! wait for a slot whose holder may itself be waiting. Reviews go first, and
//! they take the slot of an agent that holds one but is not streaming. They
//! therefore only ever wait for model calls in flight, which end by themselves.
//! A multi-step short call releases its slot while it runs gated tools
//! ([`Reservation::released_while`]).
use crate::{model::Model, schema::EngineError};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{Arc, Mutex, OnceLock},
};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Target(BTreeMap<String, usize>);
impl Target {
    pub fn model(model: &Model) -> Self {
        let (provider, per_model) = model.context_limits();
        let mut limits = BTreeMap::new();
        limits.insert(
            format!("provider:{}", model.provider_id),
            provider.unwrap_or(usize::MAX),
        );
        limits.insert(
            format!("model:{}/{}", model.provider_id, model.model_id),
            per_model.unwrap_or(usize::MAX),
        );
        Self(limits)
    }
    fn overlaps(&self, other: &Self) -> bool {
        self.0.iter().any(|(k, limit)| {
            other
                .0
                .get(k)
                .is_some_and(|n| (*n).min(*limit) != usize::MAX)
        })
    }
}
/// What a reservation is for.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// An agent's run: streams only while `inflight`.
    Agent,
    /// One auxiliary call or fork: streams for as long as it is held.
    Short,
    /// A short call that an agent's tool call is waiting for.
    Review,
    /// A call nothing waits for: uses only slots no agent's run could need and gives
    /// its slot up as soon as anything else waits for one.
    Background,
}
struct Entry {
    kind: Kind,
    target: Target,
    held: bool,
    blockers: BTreeSet<String>,
    /// Empty for session work that reports no agent turn status.
    display: String,
    parent: Option<String>,
    parked: bool,
    inflight: bool,
    /// Competes with its descendants for slots instead of yielding to them.
    ahead: bool,
    /// Cancelled to make a background call give up its slot.
    yields: CancellationToken,
}
impl Entry {
    fn eligible(&self) -> bool {
        !self.parked && (self.ahead || self.blockers.is_empty())
    }
}
#[derive(Default)]
struct Queue {
    priority: BTreeMap<String, BTreeSet<String>>,
    entries: BTreeMap<String, Entry>,
    fifo: VecDeque<String>,
}
impl Queue {
    /// Whether `key` (with `limit` slots) has one for a reservation of `kind`.
    fn has_room(&self, kind: Kind, key: &str, limit: usize) -> bool {
        self.entries
            .values()
            .filter(|e| {
                let runs = kind == Kind::Background && e.kind == Kind::Agent && !e.parked;
                (e.held || runs) && e.target.0.contains_key(key)
            })
            .filter(|e| kind != Kind::Review || e.kind != Kind::Agent || e.inflight)
            .count()
            < limit
    }
    /// Takes the slots of idle agents until `target`'s limits hold again.
    fn preempt_idle(&mut self, target: &Target) {
        for (key, limit) in &target.0 {
            let mut held = self
                .entries
                .values()
                .filter(|e| e.held && e.target.0.contains_key(key))
                .count();
            for entry in self.entries.values_mut() {
                if held <= *limit {
                    break;
                }
                if entry.held
                    && entry.kind == Kind::Agent
                    && !entry.inflight
                    && entry.target.0.contains_key(key)
                {
                    entry.held = false;
                    held -= 1;
                }
            }
        }
    }
}
type Status = Arc<dyn Fn(&str, &str) + Send + Sync>;
#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    changed: Notify,
}
pub(crate) struct Scheduler {
    shared: Arc<Shared>,
    status: Option<Status>,
    namespace: String,
}
impl Default for Scheduler {
    fn default() -> Self {
        Self::new(None)
    }
}
pub(crate) struct Reservation {
    scheduler: Arc<Scheduler>,
    id: String,
}
impl Reservation {
    /// Runs `work` without holding the slot, then waits for a slot again.
    pub async fn released_while<T>(
        &self,
        cancel: &CancellationToken,
        work: impl Future<Output = T>,
    ) -> Result<T, EngineError> {
        self.scheduler.pause_key(&self.id);
        let result = work.await;
        self.scheduler.acquire_key(&self.id, cancel).await?;
        Ok(result)
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        self.scheduler.finish(&self.id);
    }
}
pub(crate) struct InFlight {
    scheduler: Arc<Scheduler>,
    id: String,
}
impl Drop for InFlight {
    fn drop(&mut self) {
        let mut waiting = None;
        let mut q = self.scheduler.shared.queue.lock().unwrap();
        if let Some(entry) = q.entries.get_mut(&self.id) {
            entry.inflight = false;
            entry.held = false;
            if !entry.blockers.is_empty() {
                waiting = Some(entry.display.clone());
            }
        }
        drop(q);
        if let Some(id) = waiting {
            self.scheduler.notify_status(&id, "waiting");
        }
        self.scheduler.shared.changed.notify_waiters();
    }
}
impl Scheduler {
    fn new(status: Option<Status>) -> Self {
        static SHARED: OnceLock<Arc<Shared>> = OnceLock::new();
        Self {
            shared: SHARED.get_or_init(Arc::default).clone(),
            status,
            namespace: uuid::Uuid::new_v4().to_string(),
        }
    }
    /// A scheduler that reports each entry's waiting/running transitions to `status`.
    pub fn reporting(status: impl Fn(&str, &str) + Send + Sync + 'static) -> Self {
        Self::new(Some(Arc::new(status)))
    }
    fn notify_status(&self, id: &str, status: &str) {
        if !id.is_empty()
            && let Some(callback) = &self.status
        {
            callback(id, status);
        }
    }
    fn key(&self, id: &str) -> String {
        format!("{}:{id}", self.namespace)
    }
    pub fn register(
        self: &Arc<Self>,
        id: String,
        display: String,
        target: Target,
        parent: Option<&str>,
    ) -> Reservation {
        self.register_kind(Kind::Agent, id, display, target, parent)
    }
    fn register_kind(
        self: &Arc<Self>,
        kind: Kind,
        id: String,
        display: String,
        target: Target,
        parent: Option<&str>,
    ) -> Reservation {
        let id = self.key(&id);
        let parent = parent.map(|p| self.key(p));
        let mut q = self.shared.queue.lock().unwrap();
        let mut waiting = Vec::new();
        let mut ancestor = parent.clone();
        while let Some(ancestor_id) = ancestor {
            let Some(entry) = q.entries.get_mut(&ancestor_id) else {
                break;
            };
            if entry.target.overlaps(&target) {
                if !entry.inflight {
                    entry.held = false;
                    waiting.push(entry.display.clone());
                }
                entry.blockers.insert(id.clone());
            }
            ancestor = entry.parent.clone();
        }
        q.entries.insert(
            id.clone(),
            Entry {
                kind,
                target,
                held: false,
                blockers: BTreeSet::new(),
                display,
                parent,
                parked: false,
                inflight: false,
                ahead: false,
                yields: CancellationToken::new(),
            },
        );
        q.fifo.push_back(id.clone());
        drop(q);
        for id in waiting {
            self.notify_status(&id, "waiting");
        }
        self.shared.changed.notify_waiters();
        Reservation {
            scheduler: self.clone(),
            id,
        }
    }
    /// From now on `id` takes the next free slot rather than yielding to its descendants:
    /// a user's message waits for its calls.
    pub fn go_ahead(&self, id: &str) {
        let id = self.key(id);
        let mut q = self.shared.queue.lock().unwrap();
        match q.entries.get_mut(&id) {
            Some(entry) if !entry.ahead => {
                entry.ahead = true;
                if entry.held {
                    return;
                }
            }
            _ => return,
        }
        q.fifo.retain(|i| i != &id);
        q.fifo.push_front(id);
        drop(q);
        self.shared.changed.notify_waiters();
    }
    /// Temporarily let an owner service a scope request ahead of its descendants.
    /// This yields reservations; the requester is parked only by an explicit wait.
    pub fn prioritize_owner(&self, owner: &str) {
        let owner = self.key(owner);
        let mut q = self.shared.queue.lock().unwrap();
        if q.priority.contains_key(&owner) {
            return;
        }
        let Some(entry) = q.entries.get(&owner) else {
            return;
        };
        let target = entry.target.clone();
        // The owner still yields to short calls: its own tool call may be
        // waiting for one.
        let blockers = entry
            .blockers
            .iter()
            .filter(|id| q.entries.get(*id).is_some_and(|e| e.kind == Kind::Agent))
            .cloned()
            .collect::<BTreeSet<_>>();
        q.priority.insert(owner.clone(), blockers.clone());
        if let Some(entry) = q.entries.get_mut(&owner) {
            entry.blockers.retain(|id| !blockers.contains(id));
        }
        for (id, entry) in &mut q.entries {
            if id != &owner && blockers.contains(id) && entry.target.overlaps(&target) {
                entry.blockers.insert(owner.clone());
                if !entry.inflight {
                    entry.held = false;
                }
            }
        }
        q.fifo.retain(|id| id != &owner);
        q.fifo.push_front(owner);
        drop(q);
        self.shared.changed.notify_waiters();
    }
    pub fn release_owner(&self, owner: &str) {
        let owner = self.key(owner);
        let mut q = self.shared.queue.lock().unwrap();
        let Some(blockers) = q.priority.remove(&owner) else {
            return;
        };
        let live = blockers
            .into_iter()
            .filter(|id| q.entries.get(id).is_some_and(|e| !e.parked))
            .collect::<BTreeSet<_>>();
        for entry in q.entries.values_mut() {
            entry.blockers.remove(&owner);
        }
        if let Some(entry) = q.entries.get_mut(&owner) {
            entry.blockers.extend(live);
            if !entry.inflight && !entry.blockers.is_empty() {
                entry.held = false;
            }
        }
        drop(q);
        self.shared.changed.notify_waiters();
    }
    pub fn pause(&self, id: &str) {
        self.pause_key(&self.key(id));
    }
    fn pause_key(&self, id: &str) {
        let mut q = self.shared.queue.lock().unwrap();
        if let Some(e) = q.entries.get_mut(id) {
            e.held = false;
        }
        q.fifo.retain(|i| i != id);
        drop(q);
        self.shared.changed.notify_waiters();
    }
    pub fn contains(&self, id: &str) -> bool {
        self.shared
            .queue
            .lock()
            .unwrap()
            .entries
            .contains_key(&self.key(id))
    }
    pub fn retarget(&self, id: &str, target: Target) {
        let id = self.key(id);
        let mut q = self.shared.queue.lock().unwrap();
        if q.entries.get(&id).is_none_or(|e| e.target == target) {
            return;
        }
        q.entries.get_mut(&id).unwrap().target = target.clone();
        q.entries.get_mut(&id).unwrap().held = false;
        q.fifo.retain(|i| i != &id);
        let descendants = q
            .entries
            .iter()
            .filter_map(|(child_id, child)| {
                let mut ancestor = child.parent.as_ref();
                while let Some(parent) = ancestor {
                    if parent == &id {
                        return (!child.parked && child.target.overlaps(&target))
                            .then(|| child_id.clone());
                    }
                    ancestor = q.entries.get(parent).and_then(|e| e.parent.as_ref());
                }
                None
            })
            .collect();
        q.entries.get_mut(&id).unwrap().blockers = descendants;
        for entry in q.entries.values_mut() {
            entry.blockers.remove(&id);
        }
        let mut ancestor = q.entries.get(&id).and_then(|e| e.parent.clone());
        while let Some(parent) = ancestor {
            let Some(entry) = q.entries.get_mut(&parent) else {
                break;
            };
            if entry.target.overlaps(&target) {
                if !entry.inflight {
                    entry.held = false;
                }
                entry.blockers.insert(id.clone());
            }
            ancestor = entry.parent.clone();
        }
        drop(q);
        self.shared.changed.notify_waiters();
    }
    pub fn park(&self, id: &str) {
        self.pause(id);
        let id = self.key(id);
        let mut q = self.shared.queue.lock().unwrap();
        if let Some(e) = q.entries.get_mut(&id) {
            e.parked = true;
        }
        for e in q.entries.values_mut() {
            e.blockers.remove(&id);
        }
        drop(q);
        self.shared.changed.notify_waiters();
    }
    pub fn wake(&self, id: &str) {
        let id = self.key(id);
        let mut q = self.shared.queue.lock().unwrap();
        let Some(entry) = q.entries.get_mut(&id) else {
            return;
        };
        entry.parked = false;
        let target = entry.target.clone();
        let mut ancestor = entry.parent.clone();
        while let Some(parent) = ancestor {
            let Some(entry) = q.entries.get_mut(&parent) else {
                break;
            };
            if entry.target.overlaps(&target) {
                if !entry.inflight {
                    entry.held = false;
                }
                entry.blockers.insert(id.clone());
            }
            ancestor = entry.parent.clone();
        }
        drop(q);
        self.shared.changed.notify_waiters();
    }
    fn finish(&self, id: &str) {
        let mut q = self.shared.queue.lock().unwrap();
        q.priority.remove(id);
        for blockers in q.priority.values_mut() {
            blockers.remove(id);
        }
        q.entries.remove(id);
        q.fifo.retain(|i| i != id);
        for entry in q.entries.values_mut() {
            entry.blockers.remove(id);
        }
        drop(q);
        self.shared.changed.notify_waiters();
    }
    pub async fn acquire(&self, id: &str, cancel: &CancellationToken) -> Result<(), EngineError> {
        self.acquire_key(&self.key(id), cancel).await
    }
    async fn acquire_key(&self, id: &str, cancel: &CancellationToken) -> Result<(), EngineError> {
        let mut previous = None;
        loop {
            let changed = self.shared.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if cancel.is_cancelled() {
                return Err(EngineError::cancelled());
            }
            let (ready, display, position) = {
                let mut q = self.shared.queue.lock().unwrap();
                let Some(entry) = q.entries.get(id) else {
                    return Err(EngineError::bad("context reservation ended"));
                };
                if entry.held {
                    return Ok(());
                }
                let target = entry.target.clone();
                let display = entry.display.clone();
                let kind = entry.kind;
                let eligible = entry.eligible();
                if eligible && !q.fifo.iter().any(|i| i == id) {
                    q.fifo.push_back(id.into());
                }
                let position = q.fifo.iter().position(|i| i == id).unwrap_or(q.fifo.len());
                let earlier = q
                    .fifo
                    .iter()
                    .enumerate()
                    .filter_map(|(at, i)| q.entries.get(i).map(|e| (at, e)))
                    .filter(|(at, e)| match (kind, e.kind) {
                        (Kind::Review, Kind::Review) => *at < position,
                        (Kind::Review, _) => false,
                        (_, Kind::Review) => true,
                        (Kind::Background, k) if k != Kind::Background => true,
                        (_, Kind::Background) if kind != Kind::Background => false,
                        _ => *at < position,
                    })
                    .filter(|(_, e)| e.eligible() && e.target.overlaps(&target))
                    .count();
                let capacity = target
                    .0
                    .iter()
                    .all(|(key, limit)| q.has_room(kind, key, *limit));
                let ready = eligible && earlier == 0 && capacity;
                if ready {
                    q.entries.get_mut(id).unwrap().held = true;
                    q.fifo.retain(|i| i != id);
                    if kind == Kind::Review {
                        q.preempt_idle(&target);
                    }
                } else if eligible && kind != Kind::Background {
                    for e in q.entries.values().filter(|e| e.held) {
                        if e.kind == Kind::Background && e.target.overlaps(&target) {
                            e.yields.cancel();
                        }
                    }
                }
                (
                    ready,
                    (kind != Kind::Background).then_some(display),
                    earlier + 1,
                )
            };
            let status = if ready {
                "running".into()
            } else {
                format!("queued:{position}")
            };
            if previous.as_ref() != Some(&status) {
                if let Some(display) = display {
                    self.notify_status(&display, &status);
                }
                previous = Some(status);
            }
            if ready {
                self.shared.changed.notify_waiters();
                return Ok(());
            }
            tokio::select! { _ = cancel.cancelled() => return Err(EngineError::cancelled()), _ = &mut changed => {} }
        }
    }
    pub async fn enter(
        self: &Arc<Self>,
        id: &str,
        cancel: &CancellationToken,
    ) -> Result<InFlight, EngineError> {
        loop {
            self.acquire(id, cancel).await?;
            let key = self.key(id);
            let mut q = self.shared.queue.lock().unwrap();
            let entry = q
                .entries
                .get_mut(&key)
                .ok_or_else(|| EngineError::bad("context reservation ended"))?;
            if entry.held && entry.eligible() {
                entry.inflight = true;
                return Ok(InFlight {
                    scheduler: self.clone(),
                    id: key,
                });
            }
        }
    }
    pub async fn short(
        self: &Arc<Self>,
        owner: &str,
        model: &Model,
        cancel: &CancellationToken,
    ) -> Result<Reservation, EngineError> {
        self.short_named(owner, owner, model, cancel).await
    }
    pub async fn short_named(
        self: &Arc<Self>,
        owner: &str,
        display: &str,
        model: &Model,
        cancel: &CancellationToken,
    ) -> Result<Reservation, EngineError> {
        self.short_kind(Kind::Short, Some(owner), display, model, cancel)
            .await
    }
    /// The slot for a safety review of one of `owner`'s calls.
    pub async fn review(
        self: &Arc<Self>,
        owner: &str,
        display: &str,
        model: &Model,
        cancel: &CancellationToken,
    ) -> Result<Reservation, EngineError> {
        self.short_kind(Kind::Review, Some(owner), display, model, cancel)
            .await
    }
    /// Session work, such as reading the approval ledger, has no agent whose
    /// reservation it yields or whose turn status it reports. It still observes
    /// the provider limits and review priority.
    pub async fn review_detached(
        self: &Arc<Self>,
        model: &Model,
        cancel: &CancellationToken,
    ) -> Result<Reservation, EngineError> {
        self.short_kind(Kind::Review, None, "", model, cancel).await
    }
    /// A slot for a call nothing waits for, and the token that tells it to stop so that
    /// something else can have the slot.
    pub async fn background(
        self: &Arc<Self>,
        model: &Model,
        cancel: &CancellationToken,
    ) -> Result<(Reservation, CancellationToken), EngineError> {
        let id = format!("background-{}", uuid::Uuid::new_v4());
        let reservation = self.register_kind(
            Kind::Background,
            id,
            String::new(),
            Target::model(model),
            None,
        );
        self.acquire_key(&reservation.id, cancel).await?;
        let q = self.shared.queue.lock().unwrap();
        let yields = q.entries[&reservation.id].yields.clone();
        drop(q);
        Ok((reservation, yields))
    }
    async fn short_kind(
        self: &Arc<Self>,
        kind: Kind,
        owner: Option<&str>,
        display: &str,
        model: &Model,
        cancel: &CancellationToken,
    ) -> Result<Reservation, EngineError> {
        let reservation = self.register_kind(
            kind,
            format!("short-{}", uuid::Uuid::new_v4()),
            display.into(),
            Target::model(model),
            owner,
        );
        self.acquire_key(&reservation.id, cancel).await?;
        Ok(reservation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// One slot of a provider no other test uses.
    fn one_slot() -> Target {
        Target(BTreeMap::from([(
            format!("provider:{}", uuid::Uuid::new_v4()),
            1,
        )]))
    }
    async fn soon<T>(work: impl Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(10), work)
            .await
            .expect("waited for a slot")
    }
    /// Whether the reservation is still queued after a while.
    async fn waits(scheduler: &Arc<Scheduler>, id: &str) -> bool {
        tokio::time::timeout(
            Duration::from_millis(100),
            scheduler.acquire(id, &CancellationToken::new()),
        )
        .await
        .is_err()
    }

    #[tokio::test]
    async fn a_review_takes_the_slot_of_an_agent_that_is_not_streaming() {
        let scheduler = Arc::new(Scheduler::default());
        let (target, cancel) = (one_slot(), CancellationToken::new());
        let agent = |id: &str| scheduler.register(id.into(), id.into(), target.clone(), None);
        let _holder = agent("holder");
        let _other = agent("other");
        // The holder prepares its request: agents wait for it.
        soon(scheduler.acquire("holder", &cancel)).await.unwrap();
        assert!(waits(&scheduler, "other").await);
        let review = scheduler.register_kind(
            Kind::Review,
            "review".into(),
            "other".into(),
            target.clone(),
            Some("other"),
        );
        soon(scheduler.acquire("review", &cancel)).await.unwrap();
        // The limit still holds: the holder waits for the review.
        assert!(waits(&scheduler, "holder").await);
        drop(review);
        soon(scheduler.acquire("other", &cancel)).await.unwrap();
    }

    #[tokio::test]
    async fn a_background_call_never_keeps_a_slot_from_anything_else() {
        let scheduler = Arc::new(Scheduler::default());
        let (target, cancel) = (one_slot(), CancellationToken::new());
        let background = |id: &str| {
            scheduler.register_kind(
                Kind::Background,
                id.into(),
                String::new(),
                target.clone(),
                None,
            )
        };
        let register = |kind, id: &str| {
            scheduler.register_kind(kind, id.into(), id.into(), target.clone(), None)
        };
        let yields = |id: &str| {
            let q = scheduler.shared.queue.lock().unwrap();
            q.entries[&scheduler.key(id)].yields.clone()
        };
        // It waits while an agent runs, also between the agent's model calls.
        let agent = register(Kind::Agent, "agent");
        let first = background("first");
        assert!(waits(&scheduler, "first").await);
        soon(scheduler.acquire("agent", &cancel)).await.unwrap();
        drop(agent);
        // Once it has the slot, whoever asks next gets it.
        for kind in [Kind::Agent, Kind::Short, Kind::Review] {
            soon(scheduler.acquire("first", &cancel)).await.unwrap();
            let first_yields = yields("first");
            assert!(!first_yields.is_cancelled());
            let other = register(kind, "other");
            assert!(waits(&scheduler, "other").await);
            assert!(first_yields.is_cancelled());
            scheduler.pause("first");
            let next = background("next");
            soon(scheduler.acquire("other", &cancel)).await.unwrap();
            assert!(waits(&scheduler, "next").await);
            drop((other, next));
            let mut q = scheduler.shared.queue.lock().unwrap();
            q.entries.get_mut(&scheduler.key("first")).unwrap().yields = Default::default();
        }
        drop(first);
    }

    #[tokio::test]
    async fn an_agent_holds_no_slot_while_it_runs_tools() {
        let scheduler = Arc::new(Scheduler::default());
        let (target, cancel) = (one_slot(), CancellationToken::new());
        let agent = |id: &str| scheduler.register(id.into(), id.into(), target.clone(), None);
        let _first = agent("first");
        let _second = agent("second");
        let stream = soon(scheduler.enter("first", &cancel)).await.unwrap();
        assert!(waits(&scheduler, "second").await);
        drop(stream);
        soon(scheduler.enter("second", &cancel)).await.unwrap();
    }

    #[tokio::test]
    async fn a_review_is_next_after_the_model_call_in_flight() {
        let scheduler = Arc::new(Scheduler::default());
        let (target, cancel) = (one_slot(), CancellationToken::new());
        let agent = |id: &str| scheduler.register(id.into(), id.into(), target.clone(), None);
        let _streaming = agent("streaming");
        let _queued = agent("queued");
        let stream = soon(scheduler.enter("streaming", &cancel)).await.unwrap();
        assert!(waits(&scheduler, "queued").await);
        let review = scheduler.register_kind(
            Kind::Review,
            "review".into(),
            "queued".into(),
            target.clone(),
            Some("queued"),
        );
        assert!(waits(&scheduler, "review").await);
        drop(stream);
        // Neither the next request of the same agent nor the earlier queued one.
        assert!(waits(&scheduler, "streaming").await);
        assert!(waits(&scheduler, "queued").await);
        soon(scheduler.acquire("review", &cancel)).await.unwrap();
        drop(review);
        soon(scheduler.acquire("queued", &cancel)).await.unwrap();
    }

    #[tokio::test]
    async fn an_owner_serving_a_scope_request_still_gets_its_own_review() {
        let scheduler = Arc::new(Scheduler::default());
        let (target, cancel) = (one_slot(), CancellationToken::new());
        let _owner = scheduler.register("owner".into(), "owner".into(), target.clone(), None);
        let _child = scheduler.register(
            "child".into(),
            "child".into(),
            target.clone(),
            Some("owner"),
        );
        let review = scheduler.register_kind(
            Kind::Review,
            "review".into(),
            "owner".into(),
            target.clone(),
            Some("owner"),
        );
        scheduler.prioritize_owner("owner");
        soon(scheduler.acquire("review", &cancel)).await.unwrap();
        drop(review);
        soon(scheduler.acquire("owner", &cancel)).await.unwrap();
        scheduler.release_owner("owner");
    }

    #[tokio::test]
    async fn a_short_call_releases_its_slot_while_it_runs_tools() {
        let scheduler = Arc::new(Scheduler::default());
        let (target, cancel) = (one_slot(), CancellationToken::new());
        let fork = scheduler.register_kind(
            Kind::Short,
            "fork".into(),
            "fork".into(),
            target.clone(),
            None,
        );
        soon(scheduler.acquire("fork", &cancel)).await.unwrap();
        let review = scheduler.register_kind(
            Kind::Review,
            "review".into(),
            "fork".into(),
            target.clone(),
            None,
        );
        assert!(waits(&scheduler, "review").await);
        let work = async {
            soon(scheduler.acquire("review", &cancel)).await.unwrap();
            drop(review);
        };
        soon(fork.released_while(&cancel, work)).await.unwrap();
        soon(scheduler.acquire("fork", &cancel)).await.unwrap();
    }
    #[tokio::test]
    async fn skill_selection_reviews_precede_selector_at_one_slot() {
        let scheduler = Arc::new(Scheduler::default());
        let target = one_slot();
        let cancel = CancellationToken::new();
        let _agent = scheduler.register("agent".into(), "agent".into(), target.clone(), None);
        soon(scheduler.acquire("agent", &cancel)).await.unwrap();
        let review = scheduler.register_kind(
            Kind::Review,
            "review".into(),
            "agent".into(),
            target.clone(),
            Some("agent"),
        );
        let selector = scheduler.register_kind(
            Kind::Short,
            "selector".into(),
            "agent".into(),
            target,
            Some("agent"),
        );
        scheduler.pause("agent");
        assert!(waits(&scheduler, "selector").await);
        soon(scheduler.acquire("review", &cancel)).await.unwrap();
        assert!(waits(&scheduler, "selector").await);
        drop(review);
        soon(scheduler.acquire("selector", &cancel)).await.unwrap();
        drop(selector);
        soon(scheduler.acquire("agent", &cancel)).await.unwrap();
    }
}
