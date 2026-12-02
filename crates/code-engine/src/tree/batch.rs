//! Concurrency of the calls one response runs in parallel.
use super::*;
use tokio::{
    sync::{OwnedSemaphorePermit, Semaphore},
    time::Instant,
};

/// Parallel calls other than `task`, which are short.
const SHORT_CALLS: usize = 4;

pub(crate) struct Batch {
    /// Every call of the batch backgrounds against this one start, so a steer moves
    /// siblings together however late each got its slot.
    pub started: Instant,
    slots: usize,
    tasks: Arc<Semaphore>,
    /// Slots of children that outlive their call: blocked on a question, or in the background.
    kept: Mutex<Vec<(CancellationToken, OwnedSemaphorePermit)>>,
    running: Mutex<usize>,
    short: Semaphore,
}
impl Batch {
    pub fn new(state: &State) -> Self {
        // A full parent still tries one launch, which reports the cap.
        let slots = launch::free_slots(state).clamp(1, Semaphore::MAX_PERMITS);
        Self {
            started: Instant::now(),
            slots,
            tasks: Arc::new(Semaphore::new(slots)),
            kept: Mutex::default(),
            running: Mutex::default(),
            short: Semaphore::new(SHORT_CALLS),
        }
    }
    /// Runs `work`, of a `task` call if it has a `launch`, once the call has a slot, which its child keeps while it lives. When
    /// no call is left waiting for a report, the queued tasks start and report the cap: the
    /// children then live in the background or await the parent's answer, and holding the
    /// parent for them would keep it from that answer, or from the user's message.
    pub async fn run(
        &self,
        state: &State,
        launch: Option<Launch>,
        work: impl Future<Output = ToolOutput>,
    ) -> ToolOutput {
        let Some(launch) = launch else {
            let _permit = self.short.acquire().await;
            return work.await;
        };
        let permit = self.task_slot(state).await;
        *self.running.lock().unwrap() += 1;
        let output = work.await;
        let mut running = self.running.lock().unwrap();
        *running -= 1;
        let mut kept = self.kept.lock().unwrap();
        if let (Some(permit), Some(finished)) = (permit, launch.get()) {
            kept.push((finished.clone(), permit));
        }
        kept.retain(|(finished, _)| !finished.is_cancelled());
        if *running == 0 && kept.len() == self.slots {
            self.tasks.close();
        }
        output
    }
    /// `None` once the queued tasks no longer wait for a slot.
    async fn task_slot(&self, state: &State) -> Option<OwnedSemaphorePermit> {
        let acquire = self.tasks.clone().acquire_owned();
        tokio::pin!(acquire);
        loop {
            let changed = state.control.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            self.kept
                .lock()
                .unwrap()
                .retain(|(finished, _)| !finished.is_cancelled());
            tokio::select! {
                biased;
                permit = &mut acquire => return permit.ok(),
                _ = &mut changed => {},
            }
        }
    }
}
