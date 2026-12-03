//! A safety review's time. Its own deadline stops while it waits for a model slot
//! (another call may be streaming on a provider with one slot); those waits have a
//! bound of their own, so a review never waits without end.
use std::{sync::Mutex, time::Duration};
use tokio::{sync::Notify, time::Instant};

/// Why a review ran out of time.
#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum TimedOut {
    #[error("safety review timed out after {0}s")]
    Review(u64),
    #[error("safety review timed out: no model slot came free within {0}s")]
    Slot(u64),
}
/// Told when the waits for a slot start (with when) and end (`None`).
type Hook = Box<dyn Fn(Option<Instant>) + Send + Sync>;
pub(crate) struct Clock {
    own: Duration,
    slot: Duration,
    state: Mutex<State>,
    changed: Notify,
    hook: Option<Hook>,
}
struct State {
    /// When its own time is up, unless it waits for a slot first.
    deadline: Instant,
    /// What is left of the time it may wait for slots.
    slot_left: Duration,
    /// Waits for a slot in progress, and since when.
    waiting: usize,
    since: Instant,
    /// When it started: a wait it joins counts from then at the earliest.
    started: Instant,
    /// When a wait outlasted what was left of the time for slots: its time is up.
    exhausted: Option<Instant>,
}
impl State {
    /// A wait that began after its own time was up stops nothing: it is late.
    fn paused(&self) -> bool {
        self.waiting > 0 && self.since < self.deadline
    }
}
impl Clock {
    /// `own` for the review itself; on top of it, up to `slot` waiting for model slots.
    pub fn new(own: Duration, slot: Duration) -> Self {
        let now = Instant::now();
        Self {
            own,
            slot,
            state: Mutex::new(State {
                deadline: now + own,
                slot_left: slot,
                waiting: 0,
                since: now,
                started: now,
                exhausted: None,
            }),
            changed: Notify::new(),
            hook: None,
        }
    }
    /// The time of one review, and of the waits for a model slot on top of it.
    pub fn for_review(config: &code_config::Config) -> Self {
        let (own, slot) = config.review_times();
        Self::new(own, slot)
    }
    /// `hook` hears when waits for a slot start and end.
    pub fn telling(mut self, hook: impl Fn(Option<Instant>) + Send + Sync + 'static) -> Self {
        self.hook = Some(Box::new(hook));
        self
    }
    /// Its own time starts again from now.
    pub fn restart(&self) {
        let mut state = self.state.lock().unwrap();
        let now = Instant::now();
        (state.deadline, state.started) = (now + self.own, now);
        drop(state);
        self.changed.notify_waiters();
    }
    /// When its own time is up, as things stand.
    pub fn deadline(&self) -> Instant {
        self.state.lock().unwrap().deadline
    }
    fn due(&self) -> (Instant, TimedOut) {
        let state = self.state.lock().unwrap();
        if let Some(at) = state.exhausted {
            (at, TimedOut::Slot(self.slot.as_secs()))
        } else if state.paused() {
            (
                state.since + state.slot_left,
                TimedOut::Slot(self.slot.as_secs()),
            )
        } else {
            (state.deadline, TimedOut::Review(self.own.as_secs()))
        }
    }
    /// Whether its time is up.
    pub fn is_over(&self) -> bool {
        Instant::now() >= self.due().0
    }
    /// Resolves when its time is up, and says why.
    pub async fn expired(&self) -> TimedOut {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            let (at, _) = self.due();
            tokio::select! {
                _ = tokio::time::sleep_until(at) => {
                    // A wait may have ended meanwhile: why is as things stand now.
                    let (at, why) = self.due();
                    if at <= Instant::now() {
                        return why;
                    }
                }
                _ = changed => {}
            }
        }
    }
    /// Its own time stands still until the returned guard drops: the review waits
    /// for a model slot.
    pub fn slot_wait(&self) -> SlotWait<'_> {
        self.begin(Instant::now());
        SlotWait { clock: self }
    }
    /// A wait for a slot, which began at `from`, starts; [`Self::end`] ends it.
    pub fn begin(&self, from: Instant) {
        let first = {
            let mut state = self.state.lock().unwrap();
            state.waiting += 1;
            if state.waiting == 1 {
                state.since = from.max(state.started);
            }
            (state.waiting == 1).then_some(state.since)
        };
        if let (Some(since), Some(hook)) = (first, &self.hook) {
            hook(Some(since));
        }
        self.changed.notify_waiters();
    }
    /// A wait that [`Self::begin`] started ends.
    pub fn end(&self) {
        let last = {
            let mut state = self.state.lock().unwrap();
            if state.paused() && state.waiting == 1 {
                let elapsed = state.since.elapsed();
                let waited = elapsed.min(state.slot_left);
                // A slot that came only after the time for slots was up is too late.
                if elapsed > state.slot_left {
                    state.exhausted = Some(state.since + state.slot_left);
                }
                state.slot_left -= waited;
                state.deadline += waited;
            }
            state.waiting -= 1;
            state.waiting == 0
        };
        if last && let Some(hook) = &self.hook {
            hook(None);
        }
        self.changed.notify_waiters();
    }
}
pub(crate) struct SlotWait<'a> {
    clock: &'a Clock,
}
impl Drop for SlotWait<'_> {
    fn drop(&mut self) {
        self.clock.end();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[tokio::test(start_paused = true)]
    async fn waiting_for_a_slot_stops_the_reviews_own_time() {
        let clock = Clock::new(Duration::from_secs(10), Duration::from_secs(30));
        let start = Instant::now();
        tokio::time::sleep(Duration::from_secs(4)).await;
        {
            let _wait = clock.slot_wait();
            let _nested = clock.slot_wait();
            tokio::time::sleep(Duration::from_secs(20)).await;
            assert!(!clock.is_over());
        }
        // 6 s of its own time are left.
        let why = clock.expired().await;
        assert!(matches!(why, TimedOut::Review(10)), "{why}");
        assert_eq!(Instant::now() - start, Duration::from_secs(30));
    }

    #[tokio::test(start_paused = true)]
    async fn waits_for_slots_have_a_bound_of_their_own() {
        let clock = Clock::new(Duration::from_secs(10), Duration::from_secs(30));
        let start = Instant::now();
        {
            let _wait = clock.slot_wait();
            tokio::time::sleep(Duration::from_secs(20)).await;
        }
        let wait = clock.slot_wait();
        // 10 s of slot time left, however long its own time would be.
        let why = clock.expired().await;
        assert_eq!(
            why.to_string(),
            "safety review timed out: no model slot came free within 30s"
        );
        assert_eq!(Instant::now() - start, Duration::from_secs(30));
        drop(wait);
        // All 30 s of slot time are used: 10 s of its own are left.
        assert!(!clock.is_over());
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert!(clock.is_over());
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_counts_from_when_it_began_and_only_within_its_own_time() {
        let clock = Clock::new(Duration::from_secs(5), Duration::from_secs(60));
        let start = Instant::now();
        tokio::time::sleep(Duration::from_secs(6)).await;
        // Joined late, a wait that began in time still stops its own time.
        clock.begin(start + Duration::from_secs(4));
        assert!(!clock.is_over());
        clock.end();
        assert_eq!(clock.deadline(), start + Duration::from_secs(7));
        tokio::time::sleep(Duration::from_secs(2)).await;
        // A wait that begins after its own time is up stops nothing.
        let late = clock.slot_wait();
        assert!(clock.is_over());
        let why = clock.expired().await;
        assert!(matches!(why, TimedOut::Review(5)), "{why}");
        drop(late);
        assert_eq!(clock.deadline(), start + Duration::from_secs(7));
        // Nor does a wait from before the review started count for it.
        let clock = Clock::new(Duration::from_secs(5), Duration::from_secs(60));
        let joined = Instant::now();
        clock.begin(start);
        tokio::time::sleep(Duration::from_secs(1)).await;
        clock.end();
        assert_eq!(clock.deadline(), joined + Duration::from_secs(6));
    }

    #[tokio::test(start_paused = true)]
    async fn a_slot_that_comes_after_the_time_for_slots_is_too_late() {
        let clock = Clock::new(Duration::from_secs(5), Duration::from_secs(10));
        let wait = clock.slot_wait();
        tokio::time::sleep(Duration::from_secs(11)).await;
        // Taken in the same moment as the time ran out: the review still fails.
        drop(wait);
        assert!(clock.is_over());
        let why = clock.expired().await;
        assert!(matches!(why, TimedOut::Slot(10)), "{why}");
        // A restart starts the time it may join waits from again.
        let joined = Instant::now();
        let clock = Clock::new(Duration::from_secs(5), Duration::from_secs(60));
        tokio::time::sleep(Duration::from_secs(2)).await;
        clock.restart();
        clock.begin(joined);
        clock.end();
        assert_eq!(clock.deadline(), Instant::now() + Duration::from_secs(5));
    }

    #[tokio::test(start_paused = true)]
    async fn a_wait_that_starts_while_it_is_watched_moves_the_end() {
        let told = Arc::new(AtomicUsize::new(0));
        let hook = told.clone();
        let clock = Arc::new(
            Clock::new(Duration::from_secs(5), Duration::from_secs(60)).telling(move |waits| {
                hook.fetch_add(if waits.is_some() { 1 } else { 100 }, Ordering::SeqCst);
            }),
        );
        let start = Instant::now();
        let watched = tokio::spawn({
            let clock = clock.clone();
            async move { clock.expired().await }
        });
        tokio::time::sleep(Duration::from_secs(3)).await;
        let wait = clock.slot_wait();
        tokio::time::sleep(Duration::from_secs(40)).await;
        assert!(!watched.is_finished());
        drop(wait);
        let why = watched.await.unwrap();
        assert!(matches!(why, TimedOut::Review(5)));
        assert_eq!(Instant::now() - start, Duration::from_secs(45));
        assert_eq!(told.load(Ordering::SeqCst), 101);
        clock.restart();
        assert_eq!(clock.deadline(), Instant::now() + Duration::from_secs(5));
    }
}
