//! Credential mutations must finish before the async runtime shuts down.
use std::time::Duration;
use std::{
    future::Future,
    sync::{Mutex, OnceLock},
};
use tokio::sync::Notify;

pub(crate) const LOCK_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const HTTP_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const STORE_TIMEOUT: Duration = Duration::from_secs(30);
/// Allow config + credential locking, two HTTP operations, five store
/// operations (including rollback/recovery), and 30 seconds of margin.
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(
    2 * LOCK_TIMEOUT.as_secs() + 2 * HTTP_TIMEOUT.as_secs() + 5 * STORE_TIMEOUT.as_secs() + 30,
);

#[derive(Default)]
struct Work {
    count: Mutex<usize>,
    changed: Notify,
}
fn work() -> &'static Work {
    static WORK: OnceLock<Work> = OnceLock::new();
    WORK.get_or_init(Work::default)
}
struct Guard;
impl Drop for Guard {
    fn drop(&mut self) {
        *work().count.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        work().changed.notify_waiters();
    }
}
pub(crate) fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    *work().count.lock().unwrap_or_else(|e| e.into_inner()) += 1;
    let guard = Guard;
    tokio::spawn(async move {
        let _guard = guard;
        future.await
    })
}
pub(crate) async fn wait() {
    loop {
        let changed = work().changed.notified();
        tokio::pin!(changed);
        changed.as_mut().enable();
        if *work().count.lock().unwrap_or_else(|e| e.into_inner()) == 0 {
            break;
        }
        changed.await;
    }
}
