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

/// Keep credential work alive during shutdown unless the user interrupts it.
pub async fn finish_work(work: impl Future<Output = ()>) {
    finish_work_with_interrupt(work, tokio::signal::ctrl_c()).await;
}
async fn finish_work_with_interrupt(
    work: impl Future<Output = ()>,
    interrupt: impl Future<Output = std::io::Result<()>>,
) {
    tokio::pin!(work);
    let interrupt = second_interrupt(interrupt);
    tokio::pin!(interrupt);
    tokio::select! {
        _ = &mut work => return,
        _ = &mut interrupt => abandon_work(),
        _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {},
    }
    eprintln!("finishing the wsmp login… (Ctrl-C again to quit now)");
    tokio::select! {
        _ = &mut work => {},
        _ = &mut interrupt => abandon_work(),
    }
}

async fn second_interrupt(signal: impl Future<Output = std::io::Result<()>>) {
    // A registration error disables the interrupt without re-polling its future.
    if signal.await.is_err() {
        std::future::pending::<()>().await;
    }
}

fn abandon_work() -> ! {
    eprintln!(
        "in-flight wsmp credential work was abandoned; if the next request says the login ended, run /login wsmp again; revoke any unused grant in the wsmp dashboard"
    );
    std::process::exit(130)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_interrupt_registration_stays_pending_when_polled_again() {
        use std::future::{Future, poll_fn};
        let interrupt = second_interrupt(std::future::ready(Err(std::io::Error::other(
            "signal unavailable",
        ))));
        tokio::pin!(interrupt);
        poll_fn(|cx| {
            assert!(interrupt.as_mut().poll(cx).is_pending());
            assert!(interrupt.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;
    }

    #[tokio::test]
    async fn drain_interrupt_helper() {
        if std::env::var_os("WSMP_DRAIN_INTERRUPT_HELPER").is_some() {
            finish_work(std::future::pending()).await;
        }
    }
    #[cfg(unix)]
    #[test]
    fn second_interrupt_during_drain_exits_immediately() {
        use std::{
            io::BufRead,
            process::{Command, Stdio},
            time::{Duration, Instant},
        };
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut child = Child(
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "owned::tests::drain_interrupt_helper",
                    "--nocapture",
                ])
                .env("WSMP_DRAIN_INTERRUPT_HELPER", "1")
                .stdout(Stdio::null())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let stderr = child.0.stderr.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            for line in std::io::BufReader::new(stderr)
                .lines()
                .map_while(std::result::Result::ok)
            {
                if line == "finishing the wsmp login… (Ctrl-C again to quit now)" {
                    let _ = tx.send(());
                } else if line.starts_with("in-flight wsmp credential work was abandoned;") {
                    assert!(line.contains(
                        "if the next request says the login ended, run /login wsmp again"
                    ));
                    return true;
                }
            }
            false
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("drain notice missing");
        assert!(
            Command::new("kill")
                .args(["-INT", &child.0.id().to_string()])
                .status()
                .unwrap()
                .success()
        );
        let start = Instant::now();
        let status = loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                break status;
            }
            assert!(
                start.elapsed() < Duration::from_secs(2),
                "Ctrl-C did not interrupt the drain"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(status.code(), Some(130));
        assert!(reader.join().unwrap(), "abandonment notice missing");
    }
}
