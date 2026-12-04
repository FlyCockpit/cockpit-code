//! Bridge login prompts to the UI without blocking input or drawing.
use code_login::{LoginUi, Notice, Question};
use std::{collections::VecDeque, sync::mpsc};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub(crate) enum Update {
    Notice(String),
    Ask(Question, oneshot::Sender<bool>),
    Done(Result<String, String>),
}

pub(crate) struct State {
    sender: mpsc::Sender<Update>,
    receiver: mpsc::Receiver<Update>,
    cancel: Option<CancellationToken>,
    pending: VecDeque<(Question, oneshot::Sender<bool>)>,
}

impl Default for State {
    fn default() -> Self {
        let (sender, receiver) = mpsc::channel();
        Self {
            sender,
            receiver,
            cancel: None,
            pending: VecDeque::new(),
        }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }
}

struct Ui(mpsc::Sender<Update>, CancellationToken);
#[async_trait::async_trait]
impl LoginUi for Ui {
    async fn ask(&self, question: Question) -> bool {
        let (sender, receiver) = oneshot::channel();
        if self.0.send(Update::Ask(question, sender)).is_err() {
            return false;
        }
        tokio::select! {
            biased;
            _ = self.1.cancelled() => false,
            answer = receiver => answer.unwrap_or(false),
        }
    }
    fn notice(&self, notice: Notice) {
        let text = match notice {
            Notice::Browser { url, opened } => {
                if opened {
                    format!("Opening {url} in your browser… If it does not open, visit that URL.")
                } else {
                    format!("Open this URL in a browser: {url}")
                }
            }
            Notice::DeviceCode {
                verification_uri,
                user_code,
                expires_in_secs,
            } => format!(
                "On any device, open {verification_uri} and type the code: {user_code} (expires in {} min)",
                expires_in_secs.div_ceil(60)
            ),
            Notice::Status(text) => text,
        };
        let _ = self.0.send(Update::Notice(text));
    }
    fn open_browser(&self, url: &str) -> bool {
        crate::links::open(url).is_ok()
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum Command {
    Login {
        instance: Option<String>,
        device: bool,
    },
    Logout {
        id: Option<String>,
    },
    Cancel,
}

pub(crate) fn parse(logout: bool, arg: &str) -> Result<Command, &'static str> {
    let mut args = arg.split_whitespace();
    let target = args.next();
    if !logout && target == Some("cancel") && args.next().is_none() {
        return Ok(Command::Cancel);
    }
    let usage = if logout {
        "usage: /logout wsmp [provider-id]"
    } else {
        "usage: /login wsmp <instance> [--device]"
    };
    if target != Some("wsmp") {
        return Err(usage);
    }
    let mut instance = None;
    let mut device = false;
    for arg in args {
        if !logout && arg == "--device" && !device {
            device = true;
        } else if !arg.starts_with('-') && instance.is_none() {
            instance = Some(arg.to_owned());
        } else {
            return Err(usage);
        }
    }
    Ok(if logout {
        Command::Logout { id: instance }
    } else {
        Command::Login { instance, device }
    })
}

impl State {
    #[cfg(test)]
    pub(crate) fn set_cancel(&mut self, cancel: CancellationToken) {
        self.cancel = Some(cancel);
    }
    #[cfg(test)]
    pub(crate) fn ask_for_test(&self, question: Question, sender: oneshot::Sender<bool>) {
        self.sender.send(Update::Ask(question, sender)).unwrap();
    }

    pub(crate) fn busy(&self) -> bool {
        self.cancel.is_some()
    }
    pub(crate) fn cancel(&self) {
        if let Some(cancel) = &self.cancel {
            cancel.cancel();
        }
    }
    pub(crate) fn start(&mut self, command: Command, dirs: code_config::Directories) {
        let cancel = CancellationToken::new();
        self.cancel = Some(cancel.clone());
        let sender = self.sender.clone();
        tokio::spawn(async move {
            let ui = Ui(sender.clone(), cancel.clone());
            let logging_in = matches!(&command, Command::Login { .. });
            let run = async {
                let client = code_engine::model::login_client().map_err(|_| {
                    "could not create the login HTTP client; check the system trust store"
                        .to_owned()
                })?;
                match command {
                    Command::Login {
                        instance: Some(instance),
                        device,
                    } => {
                        let request = code_login::LoginRequest {
                            instance,
                            force_device: device,
                            provider_id: None,
                            config_dir: dirs.config,
                            data_dir: dirs.data,
                            machine_name: None,
                        };
                        let outcome = code_login::login(&client, request, &ui, &cancel)
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok(format!(
                            "Logged in to {} as provider {}: {} models. Pick one with /model.",
                            outcome.origin,
                            outcome.provider_id,
                            outcome.models.len()
                        ))
                    }
                    Command::Logout { id } => {
                        let request = code_login::LogoutRequest {
                            provider_id: id,
                            config_dir: dirs.config,
                            data_dir: dirs.data,
                        };
                        let outcome = code_login::logout(&client, request, &ui)
                            .await
                            .map_err(|e| e.to_string())?;
                        Ok(format!(
                            "Logged out provider {}: {}, {}, provider {}.",
                            outcome.provider_id,
                            if outcome.credential_deleted {
                                "credential deleted"
                            } else {
                                "credential cleanup incomplete; unlock the keychain and run logout again, or revoke the login in the wsmp dashboard"
                            },
                            if outcome.revoked {
                                "revoked at the server"
                            } else {
                                "revocation not confirmed; revoke in the wsmp dashboard if needed"
                            },
                            if outcome.provider_removed {
                                "removed"
                            } else {
                                "kept"
                            }
                        ))
                    }
                    _ => unreachable!("login command checked before spawning"),
                }
            };
            let result = tokio::select! {
                _ = cancel.cancelled(), if !logging_in => Err("logout cancelled".into()),
                result = run => result,
            };
            let _ = sender.send(Update::Done(result));
        });
    }
    pub(crate) fn poll(&mut self) -> Vec<Update> {
        let mut updates = Vec::new();
        while let Ok(event) = self.receiver.try_recv() {
            match event {
                Update::Ask(question, sender) => self.pending.push_back((question, sender)),
                Update::Done(result) => {
                    self.cancel = None;
                    self.pending.clear();
                    updates.push(Update::Done(result));
                }
                other => updates.push(other),
            }
        }
        updates
    }
    pub(crate) fn next_question(&mut self) -> Option<(Question, oneshot::Sender<bool>)> {
        self.pending.pop_front()
    }
}

const SHUTDOWN_TIMEOUT: std::time::Duration = code_login::SHUTDOWN_TIMEOUT;

/// Cancel prompts, then keep the runtime alive for credential commits.
pub(crate) async fn finish(state: &mut State) {
    finish_work(state.finish_with(SHUTDOWN_TIMEOUT, code_login::drain)).await;
}
async fn finish_work(work: impl std::future::Future<Output = ()>) {
    finish_work_with_interrupt(work, tokio::signal::ctrl_c()).await;
}
async fn finish_work_with_interrupt(
    work: impl std::future::Future<Output = ()>,
    interrupt: impl std::future::Future<Output = std::io::Result<()>>,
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

async fn second_interrupt(signal: impl std::future::Future<Output = std::io::Result<()>>) {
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

impl State {
    /// Cancel, decline pending questions, wait for the background work, then
    /// drain in-flight credential work, all within `timeout`.
    async fn finish_with<F: std::future::Future<Output = ()>>(
        &mut self,
        timeout: std::time::Duration,
        drain: impl FnOnce(std::time::Duration) -> F,
    ) {
        self.cancel();
        self.pending.clear();
        let deadline = tokio::time::Instant::now() + timeout;
        while self.busy() && tokio::time::Instant::now() < deadline {
            self.poll();
            // Decline queued questions even when cancellation races with a new prompt.
            self.pending.clear();
            if self.busy() {
                tokio::time::sleep(
                    std::time::Duration::from_millis(10)
                        .min(deadline.saturating_duration_since(tokio::time::Instant::now())),
                )
                .await;
            }
        }
        drain(deadline.saturating_duration_since(tokio::time::Instant::now())).await;
    }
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
                    "login::tests::drain_interrupt_helper",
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

    #[test]
    fn login_arguments() {
        assert_eq!(
            parse(false, "wsmp host --device"),
            Ok(Command::Login {
                instance: Some("host".into()),
                device: true
            })
        );
        assert_eq!(
            parse(false, "wsmp"),
            Ok(Command::Login {
                instance: None,
                device: false
            })
        );
        assert!(parse(false, "other host").is_err());
        assert!(parse(false, "wsmp host --unknown").is_err());
        assert_eq!(
            parse(true, "wsmp p"),
            Ok(Command::Logout {
                id: Some("p".into())
            })
        );
    }
    #[test]
    fn login_state_drop_cancels_background_work() {
        let cancel = CancellationToken::new();
        let mut state = State::default();
        state.cancel = Some(cancel.clone());
        drop(state);
        assert!(cancel.is_cancelled());
    }

    #[tokio::test]
    async fn login_dialog_round_trip() {
        let (sender, receiver) = mpsc::channel();
        let task = tokio::spawn(async move {
            Ui(sender, CancellationToken::new())
                .ask(Question::RemoveProvider { id: "wsmp".into() })
                .await
        });
        tokio::task::yield_now().await;
        let Update::Ask(_, answer) = receiver.try_recv().unwrap() else {
            panic!("expected a question")
        };
        answer.send(false).unwrap();
        assert!(!task.await.unwrap());
    }
    #[tokio::test]
    async fn login_finish_waits_for_cancelled_operation_to_report_done() {
        let mut state = State::default();
        let cancel = CancellationToken::new();
        state.set_cancel(cancel.clone());
        let sender = state.sender.clone();
        let task = tokio::spawn(async move {
            cancel.cancelled().await;
            tokio::time::sleep(std::time::Duration::from_millis(80)).await;
            sender
                .send(Update::Done(Err("login cancelled".into())))
                .unwrap();
        });
        finish(&mut state).await;
        assert!(!state.busy());
        assert!(task.is_finished());
        task.await.unwrap();
    }
    #[tokio::test]
    async fn cancelled_login_declines_an_outstanding_prompt() {
        let (sender, receiver) = mpsc::channel();
        let cancel = CancellationToken::new();
        let ui = Ui(sender, cancel.clone());
        let answer = ui.ask(Question::RemoveProvider { id: "wsmp".into() });
        tokio::pin!(answer);
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(1), &mut answer)
                .await
                .is_err()
        );
        let prompt = receiver.try_recv().unwrap();
        cancel.cancel();
        // Keep the prompt alive: cancelling must not need a UI response or drop.
        assert!(
            !tokio::time::timeout(std::time::Duration::from_millis(100), answer)
                .await
                .expect("cancelled prompt must not block shutdown")
        );
        drop(prompt);
    }

    #[tokio::test]
    async fn login_finish_shares_one_deadline_and_calls_drain_once() {
        use std::{cell::Cell, time::Duration};
        let mut state = State::default();
        state.set_cancel(CancellationToken::new());
        let calls = Cell::new(0);
        let started = tokio::time::Instant::now();
        state
            .finish_with(Duration::from_millis(45), |remaining| {
                calls.set(calls.get() + 1);
                assert!(remaining <= Duration::from_millis(1));
                async {}
            })
            .await;
        assert_eq!(calls.get(), 1);
        assert!(started.elapsed() >= Duration::from_millis(45));
    }

    #[tokio::test]
    async fn login_finish_gives_drain_the_remaining_budget() {
        use std::{cell::Cell, time::Duration};
        let mut state = State::default();
        let calls = Cell::new(0);
        state
            .finish_with(SHUTDOWN_TIMEOUT, |remaining| {
                calls.set(calls.get() + 1);
                // An idle UI must leave the full production grace for registered work.
                assert!(remaining > SHUTDOWN_TIMEOUT - Duration::from_secs(1));
                async {}
            })
            .await;
        assert_eq!(calls.get(), 1);
    }
}
