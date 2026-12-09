use clap::Subcommand;
use code_config::{CredentialStoreKind, Directories};
use code_login::{LoginUi, Notice, Question};
use std::io::{self, IsTerminal, Write};
#[cfg(not(windows))]
use std::process::{Command, Stdio};
use tokio_util::sync::CancellationToken;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Subcommand)]
pub enum LoginTarget {
    /// Connect to your own wsmp instance.
    Wsmp {
        /// Instance host or URL (prompted for in a terminal if omitted).
        instance: Option<String>,
        /// Show a code to enter in a browser on another device (use over SSH).
        #[arg(long)]
        device: bool,
        /// Provider file ID to create (otherwise chosen from wsmp and the host).
        #[arg(long)]
        provider_id: Option<String>,
        /// Confirm the origin and provider replacement without prompting.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
pub enum LogoutTarget {
    /// Revoke the wsmp login and delete its stored credential.
    Wsmp {
        /// Provider to log out (default: wsmp).
        #[arg(long)]
        provider_id: Option<String>,
        /// Run without prompting; keep the provider unless --remove-provider is set.
        #[arg(long)]
        yes: bool,
        /// Remove the provider configuration too.
        #[arg(long)]
        remove_provider: bool,
    },
}

struct Ui {
    yes: bool,
    remove_provider: bool,
}

#[async_trait::async_trait]
impl LoginUi for Ui {
    async fn ask(&self, question: Question) -> bool {
        let prompt = match question {
            Question::RemoveProvider { .. } => return self.remove_provider,
            Question::ConfirmOrigin { origin } => {
                if self.yes {
                    return true;
                }
                if !io::stdin().is_terminal() {
                    eprintln!("pass --yes to confirm {origin} when not running in a terminal");
                    return false;
                }
                format!(
                    "Log in to {origin}? Cockpit Code will open it in your browser (or show a code) and store a token for it. [y/N]"
                )
            }
            Question::ReplaceProvider { id } => {
                if self.yes {
                    return true;
                }
                format!("Replace provider {id}? [y/N]")
            }
        };
        if !io::stdin().is_terminal() {
            return false;
        }
        let (sender, receiver) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            eprint!("{prompt} ");
            let _ = io::stderr().flush();
            let mut answer = String::new();
            let yes = io::stdin().read_line(&mut answer).is_ok()
                && matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes");
            let _ = sender.send(yes);
        });
        receiver.await.unwrap_or(false)
    }

    fn notice(&self, notice: Notice) {
        match notice {
            Notice::Browser { url, opened: true } => {
                eprintln!("Opening {url} in your browser… If it does not open, visit that URL.")
            }
            Notice::Browser { url, opened: false } => {
                eprintln!("Open this URL in a browser: {url}")
            }
            Notice::DeviceCode {
                verification_uri,
                user_code,
                expires_in_secs,
            } => eprintln!(
                "On any device, open {verification_uri} and type the code: {user_code} (expires in {} min)",
                expires_in_secs.div_ceil(60)
            ),
            Notice::Status(text) => eprintln!("{text}"),
        }
    }

    #[cfg(windows)]
    fn open_browser(&self, url: &str) -> bool {
        crate::windows::open_browser(url)
    }

    #[cfg(not(windows))]
    fn open_browser(&self, url: &str) -> bool {
        let mut command = Command::new(if cfg!(target_os = "macos") {
            "open"
        } else {
            "xdg-open"
        });
        command
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        match command.spawn() {
            Ok(mut child) => {
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                true
            }
            Err(_) => false,
        }
    }
}

pub async fn login(target: &LoginTarget, json: bool, dirs: Directories) -> Result<()> {
    let LoginTarget::Wsmp {
        instance,
        device,
        provider_id,
        yes,
    } = target;
    let instance = match instance {
        Some(instance) => instance.clone(),
        None => {
            if !io::stdin().is_terminal() {
                return Err("name the instance: cockpit-code login wsmp <host>".into());
            }
            eprint!("wsmp instance (host or URL): ");
            io::stderr().flush()?;
            let mut instance = String::new();
            io::stdin().read_line(&mut instance)?;
            instance.trim().to_owned()
        }
    };
    let client = code_engine::model::login_client()?;
    let cancel = CancellationToken::new();
    let signal = tokio::spawn({
        let cancel = cancel.clone();
        async move {
            if tokio::signal::ctrl_c().await.is_ok() {
                cancel.cancel();
            }
        }
    });
    let request = code_login::LoginRequest {
        instance,
        force_device: *device,
        provider_id: provider_id.clone(),
        config_dir: dirs.config,
        data_dir: dirs.data,
        machine_name: None,
    };
    let ui = Ui {
        yes: *yes,
        remove_provider: false,
    };
    // Wait for revocation or an installation already in progress before exit.
    let result = code_login::login(&client, request, &ui, &cancel).await;
    signal.abort();
    let outcome = result?;
    let store = match outcome.store {
        CredentialStoreKind::Keychain => "keychain",
        CredentialStoreKind::File => "file store",
    };
    if json {
        println!(
            "{}",
            serde_json::json!({"providerId": outcome.provider_id, "origin": outcome.origin, "models": outcome.models, "store": outcome.store, "flow": match outcome.flow { code_login::Flow::Loopback => "loopback", code_login::Flow::Device => "device" }})
        );
    } else {
        println!(
            "Logged in to {} as provider {} ({} models, credential in the {store}). Pick a model with /model or --model <id>/<model>.",
            outcome.origin,
            outcome.provider_id,
            outcome.models.len()
        );
    }
    Ok(())
}

pub async fn logout(target: &LogoutTarget, json: bool, dirs: Directories) -> Result<()> {
    let LogoutTarget::Wsmp {
        provider_id,
        yes,
        remove_provider,
    } = target;
    let client = code_engine::model::login_client()?;
    let outcome = code_login::logout(
        &client,
        code_login::LogoutRequest {
            provider_id: provider_id.clone(),
            config_dir: dirs.config,
            data_dir: dirs.data,
        },
        &Ui {
            yes: *yes,
            remove_provider: *remove_provider,
        },
    )
    .await?;
    if json {
        println!(
            "{}",
            serde_json::json!({"providerId": outcome.provider_id, "revoked": outcome.revoked, "providerRemoved": outcome.provider_removed, "credentialDeleted": outcome.credential_deleted})
        );
    } else {
        println!(
            "Logged out provider {}: {}, {}, provider {}.",
            outcome.provider_id,
            if outcome.credential_deleted {
                "credential deleted"
            } else {
                "credential cleanup incomplete"
            },
            if outcome.revoked {
                "revoked at the server"
            } else {
                "revocation not confirmed (revoke in the wsmp dashboard if needed)"
            },
            if outcome.provider_removed {
                "removed"
            } else {
                "kept"
            }
        );
    }
    if !outcome.credential_deleted {
        return Err("the keychain item could not be removed; unlock the keychain and run logout again, or revoke the login in the wsmp dashboard".into());
    }
    Ok(())
}

/// Keep registered credential work alive on every non-TUI exit.
pub async fn finish() {
    finish_work(code_login::drain(code_login::SHUTDOWN_TIMEOUT)).await;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documented_shutdown_wait_matches_the_drain_bound() {
        // The docs and CHANGELOG promise "up to six minutes".
        assert_eq!(
            code_login::SHUTDOWN_TIMEOUT,
            std::time::Duration::from_secs(6 * 60)
        );
        for text in [
            include_str!("../../../docs/wsmp-login.md"),
            include_str!("../../../CHANGELOG.md"),
        ] {
            let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
            assert!(text.contains("up to six minutes"));
        }
    }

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
    fn cli_login_and_logout_arguments() {
        use clap::Parser;
        let args = crate::Args::try_parse_from([
            "cockpit-code",
            "login",
            "wsmp",
            "host",
            "--device",
            "--provider-id",
            "work",
            "--yes",
            "--json",
        ])
        .unwrap();
        assert!(args.json);
        assert!(
            matches!(args.command, Some(crate::Commands::Login { target: LoginTarget::Wsmp { instance: Some(instance), device: true, provider_id: Some(id), yes: true } }) if instance == "host" && id == "work")
        );
        let args = crate::Args::try_parse_from([
            "cockpit-code",
            "logout",
            "wsmp",
            "--provider-id",
            "work",
            "--yes",
            "--remove-provider",
        ])
        .unwrap();
        assert!(
            matches!(args.command, Some(crate::Commands::Logout { target: LogoutTarget::Wsmp { provider_id: Some(id), yes: true, remove_provider: true } }) if id == "work")
        );
        assert!(crate::Args::try_parse_from(["cockpit-code", "login", "other"]).is_err());
    }
    #[tokio::test]
    async fn cli_confirmation_flags_and_provider_removal() {
        let ui = Ui {
            yes: true,
            remove_provider: false,
        };
        assert!(
            ui.ask(Question::ConfirmOrigin {
                origin: "https://example.invalid".into()
            })
            .await
        );
        assert!(
            ui.ask(Question::ReplaceProvider { id: "wsmp".into() })
                .await
        );
        assert!(!ui.ask(Question::RemoveProvider { id: "wsmp".into() }).await);
        assert!(
            Ui {
                yes: false,
                remove_provider: true
            }
            .ask(Question::RemoveProvider { id: "wsmp".into() })
            .await
        );
    }
}
