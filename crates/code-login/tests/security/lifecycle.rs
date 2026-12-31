use super::*;
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn drain_waits_for_slow_refresh_and_saves_rotation() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 30).await;
    let mut refreshes = server.hold("/api/auth/oauth2/token");
    let client = server.client();
    let reference = login.clone();
    let task = tokio::spawn(async move { access_token(&client, &reference, None).await });
    let answer = refreshes.arrival().await;
    task.abort();
    let _ = task.await;
    let drained = drain(Duration::from_secs(30));
    tokio::pin!(drained);
    tokio::select! { biased;
        _ = &mut drained => panic!("drained while a refresh was unanswered"),
        _ = tokio::task::yield_now() => {},
    }
    answer.release();
    drained.await;
    let credential = store::backend(&login)
        .unwrap()
        .load()
        .await
        .unwrap()
        .unwrap();
    assert!(credential.rejects(&Secret::new("access-secret-1")));
    assert_eq!(server.refresh_count(), 1);
}

#[tokio::test]
async fn cancelled_or_dropped_redemption_revokes_without_saving() {
    for flow in [Flow::Device, Flow::Loopback] {
        for abort in [false, true] {
            let server = Arc::new(Server::start().await);
            let tmp = tempfile::tempdir().unwrap();
            let mut redemptions = server.hold("/api/auth/oauth2/token");
            let cancel = CancellationToken::new();
            let task_cancel = cancel.clone();
            let client = server.client();
            let req = request(&server, &tmp);
            let ui = browser_ui(server.clone(), false);
            let task = tokio::spawn(async move {
                session::login_inner(
                    &client,
                    req,
                    &ui,
                    &task_cancel,
                    Some((CredentialStoreKind::File, flow)),
                )
                .await
            });
            let answer = redemptions.arrival().await;
            if abort {
                task.abort();
            } else {
                cancel.cancel();
            }
            let result = tokio::time::timeout(Duration::from_secs(30), task)
                .await
                .expect("cancellation must return while owned redemption continues");
            if !abort {
                assert!(matches!(result.unwrap(), Err(LoginError::Cancelled)));
            }
            assert_eq!(server.count("/api/auth/oauth2/revoke"), 0);
            answer.release();
            drain(Duration::from_secs(3)).await;
            server.wait_for("/api/auth/oauth2/revoke", 1).await;
            assert!(server.saw_revocation("refresh-secret-0"));
            assert!(!tmp.path().join("data/credentials/wsmp.json").exists());
            assert!(!tmp.path().join("config/providers/wsmp.json").exists());
        }
    }
}

struct FailOnce {
    inner: Box<dyn CredentialStore>,
    fail: AtomicBool,
}
#[async_trait::async_trait]
impl CredentialStore for FailOnce {
    async fn load(&self) -> Result<Option<Credential>, LoginError> {
        self.inner.load().await
    }
    async fn save(&self, credential: &Credential) -> Result<(), LoginError> {
        if self.fail.swap(false, Ordering::SeqCst) {
            Err(LoginError::Store("injected save failure".into()))
        } else {
            self.inner.save(credential).await
        }
    }
    async fn delete(&self) -> Result<(), LoginError> {
        self.inner.delete().await
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn failed_rotation_save_retries_before_use_without_refreshing_again() {
    for shutdown in [false, true] {
        let server = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let login = seed(&server, tmp.path(), 30).await;
        let backend = FailOnce {
            inner: store::backend(&login).unwrap(),
            fail: AtomicBool::new(true),
        };
        let guard = store::lock(&login).await.unwrap();
        assert!(matches!(
            tokens::refresh_locked(&server.client(), &login, None, &backend).await,
            Err(TokenError::Store(_))
        ));
        drop(guard);
        if shutdown {
            drain(Duration::from_secs(3)).await;
        }
        let token = access_token(&server.client(), &login, None).await.unwrap();
        assert!(token == Secret::new("access-secret-1"));
        assert!(backend.load().await.unwrap().unwrap().rejects(&token));
        assert_eq!(server.refresh_count(), 1);
    }
}

#[tokio::test]
async fn device_rejects_code_bearing_or_mismatched_verification_urls_and_invalid_codes() {
    let server = Server::start().await;
    let discovered = instance(&server).await;
    for (uri, code) in [
        ("/device?user_code=WDJB-MJHT", "WDJB-MJHT"),
        ("/device#code", "WDJB-MJHT"),
        ("/other", "WDJB-MJHT"),
        ("/device", "WDJB\u{202e}MJHT"),
        ("/device", "WDJB--MJHT"),
        ("/device", "ADJB-MJHT"),
        ("/device", "WDJB-MJH1"),
        ("/device", "WDJB-MJHTZ"),
        ("/device", "WDJB\nMJHT"),
    ] {
        server.set_device(json!({"device_code":"device-secret","user_code":code,"verification_uri":format!("{}{uri}",server.origin()),"expires_in":600,"interval":1}));
        let ui = Ui::new();
        assert!(matches!(
            flow::authorize(
                &server.client(),
                &discovered,
                Flow::Device,
                "machine",
                &ui,
                &CancellationToken::new()
            )
            .await,
            Err(LoginError::Protocol(_))
        ));
        assert!(ui.notices().is_empty());
    }
    assert_eq!(server.count("/api/auth/oauth2/token"), 0);
}

#[tokio::test]
async fn discovery_requires_same_origin_revocation_endpoint() {
    for endpoint in [None, Some("https://elsewhere.invalid/revoke")] {
        let server = Server::start().await;
        let mut metadata = server.metadata();
        metadata
            .as_object_mut()
            .unwrap()
            .remove("revocation_endpoint");
        if let Some(endpoint) = endpoint {
            metadata["revocation_endpoint"] = endpoint.into();
        }
        server.set_metadata(metadata);
        assert!(
            discover(&server.client(), &parse_instance(&server.origin()).unwrap())
                .await
                .is_err()
        );
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn reject_revokes_matching_refresh_token_and_reports_store_failure() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 600).await;
    reject(&server.client(), &login, &Secret::new("access-secret-0"))
        .await
        .unwrap();
    assert!(server.saw_revocation("refresh-secret-0"));
    assert!(!store::credential_path(&login).unwrap().exists());
    seed(&server, tmp.path(), 600).await;
    let error = reject(&server.client(), &login, &Secret::new("older-token"))
        .await
        .unwrap_err();
    assert!(matches!(error, TokenError::Store(_)));
    assert!(store::credential_path(&login).unwrap().exists());
    std::fs::write(store::credential_path(&login).unwrap(), b"corrupt").unwrap();
    assert!(matches!(
        reject(&server.client(), &login, &Secret::new("access-secret-0")).await,
        Err(TokenError::Store(_))
    ));
}

const DRAINING: &str = "draining";

/// A process that runs `subprocess_access_token_helper` and tells how far it is.
struct TokenProcess {
    child: tokio::process::Child,
    stderr: tokio::io::BufReader<tokio::process::ChildStderr>,
}
impl TokenProcess {
    fn spawn(server: &Server, data: &std::path::Path, vars: &[(&str, &str)]) -> Self {
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "security_tests::lifecycle::subprocess_access_token_helper",
                "--nocapture",
            ])
            .env("WSMP_TEST_PROCESS_DATA", data)
            .env("WSMP_TEST_PROCESS_ORIGIN", server.origin())
            .envs(vars.iter().copied())
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let stderr = tokio::io::BufReader::new(child.stderr.take().unwrap());
        Self { child, stderr }
    }
    /// Waits until the process says `milestone`.
    async fn reaches(&mut self, milestone: &str) {
        use tokio::io::AsyncBufReadExt;
        let mut said = String::new();
        let reached = async {
            while said.lines().last() != Some(milestone) {
                let read = self.stderr.read_line(&mut said).await.unwrap();
                assert!(read > 0, "ended before {milestone:?}: {said}");
            }
        };
        tokio::time::timeout(Duration::from_secs(30), reached)
            .await
            .unwrap_or_else(|_| panic!("never reached {milestone:?}"));
    }
    fn close_input(&mut self) {
        drop(self.child.stdin.take());
    }
    async fn succeeds(mut self) {
        use tokio::io::AsyncReadExt;
        let mut said = String::new();
        let ended = async {
            self.stderr.read_to_string(&mut said).await.unwrap();
            self.child.wait().await.unwrap()
        };
        let status = tokio::time::timeout(Duration::from_secs(60), ended)
            .await
            .expect("the process did not end");
        assert!(status.success(), "{said}");
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn subprocess_access_token_helper() {
    let Ok(data) = std::env::var("WSMP_TEST_PROCESS_DATA") else {
        return;
    };
    let login = LoginRef::new(
        "wsmp",
        std::path::Path::new(&data),
        code_config::ProviderAuth {
            kind: code_config::AuthKind::Wsmp,
            origin: std::env::var("WSMP_TEST_PROCESS_ORIGIN").unwrap(),
            store: CredentialStoreKind::File,
        },
    );
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    if let Ok(action) = std::env::var("WSMP_TEST_MUTATE") {
        let backend = store::backend(&login).unwrap();
        let _guard = store::lock(&login).await.unwrap();
        if action == "delete" {
            backend.delete().await.unwrap();
        } else {
            let instance = discover(&client, &parse_instance(login.origin()).unwrap())
                .await
                .unwrap();
            let response = serde_json::from_value(json!({"access_token":"access-secret-2", "refresh_token":"refresh-secret-2", "token_type":"Bearer", "expires_in":600, "scope":"models:invoke offline_access"})).unwrap();
            backend
                .save(&Credential::new(&instance, response).unwrap())
                .await
                .unwrap();
        }
        return;
    }
    if std::env::var_os("WSMP_TEST_DRAIN_EXIT").is_some() {
        let reference = login.clone();
        let task = tokio::spawn(async move { access_token(&client, &reference, None).await });
        // The parent closes the input once the refresh has reached the server.
        tokio::task::spawn_blocking(|| std::io::copy(&mut std::io::stdin(), &mut std::io::sink()))
            .await
            .unwrap()
            .unwrap();
        task.abort();
        let _ = task.await;
        eprintln!("{DRAINING}");
        drain(Duration::from_secs(3)).await;
    } else {
        let token = access_token(&client, &login, None).await.unwrap();
        assert!(token == Secret::new("access-secret-1"));
        drain(Duration::from_secs(3)).await;
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn two_processes_share_one_refresh_and_both_read_rotated_token() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    seed(&server, tmp.path(), 30).await;
    let mut refreshes = server.hold("/api/auth/oauth2/token");
    let mut processes = [(); 2].map(|()| TokenProcess::spawn(&server, tmp.path(), &[]));
    let answer = refreshes.arrival().await;
    // The refresh stays unanswered until the other process has found the lock taken.
    let [first, second] = &mut processes;
    tokio::select! {
        _ = first.reaches(store::LOCK_BUSY) => {},
        _ = second.reaches(store::LOCK_BUSY) => {},
        _ = refreshes.arrival() => panic!("both processes refresh at once"),
    }
    answer.release();
    drop(refreshes);
    for process in processes {
        process.succeeds().await;
    }
    assert_eq!(server.refresh_count(), 1);
}

#[tokio::test]
async fn real_login_listener_is_bound_only_to_ipv4_loopback() {
    let server = Server::start().await;
    let instance = instance(&server).await;
    let cancel = CancellationToken::new();
    let shared = cancel.clone();
    let ui = Ui::new().with_browser(move |authorization| {
        let url = url::Url::parse(authorization).unwrap();
        let redirect = url
            .query_pairs()
            .find(|(key, _)| key == "redirect_uri")
            .unwrap()
            .1
            .into_owned();
        let addr = url::Url::parse(&redirect)
            .unwrap()
            .socket_addrs(|| None)
            .unwrap()[0];
        assert_eq!(addr.ip(), std::net::Ipv4Addr::LOCALHOST);
        // /proc describes the actual listening socket, not only its advertised URL.
        #[cfg(target_os = "linux")]
        {
            let sockets = std::fs::read_to_string("/proc/net/tcp").unwrap();
            assert!(sockets.lines().any(|line| line.split_whitespace().nth(1)
                == Some(&format!("0100007F:{:04X}", addr.port()))));
            assert!(!sockets.lines().any(|line| line.split_whitespace().nth(1)
                == Some(&format!("00000000:{:04X}", addr.port()))));
        }
        shared.cancel();
    });
    assert!(matches!(
        flow::authorize(
            &server.client(),
            &instance,
            Flow::Loopback,
            "machine",
            &ui,
            &cancel
        )
        .await,
        Err(LoginError::Cancelled)
    ));
}

struct UnavailableStore;
#[async_trait::async_trait]
impl CredentialStore for UnavailableStore {
    async fn load(&self) -> Result<Option<Credential>, LoginError> {
        Err(LoginError::Store("unlock the keychain".into()))
    }
    async fn save(&self, _: &Credential) -> Result<(), LoginError> {
        Err(LoginError::Store("unlock the keychain".into()))
    }
    async fn delete(&self) -> Result<(), LoginError> {
        Err(LoginError::Store("unlock the keychain".into()))
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn unavailable_keychain_reports_incomplete_cleanup_but_deletes_file() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 600).await;
    let (revoked, deleted) = session::cleanup(
        &server.client(),
        &login,
        vec![store::backend(&login).unwrap(), Box::new(UnavailableStore)],
    )
    .await
    .unwrap();
    assert!(revoked && !deleted);
    assert!(!store::credential_path(&login).unwrap().exists());
    assert!(server.saw_revocation("refresh-secret-0"));
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn unreadable_old_credential_allows_approved_relogin_with_dashboard_notice() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    run_login(&server, &tmp, &Ui::new()).await.unwrap();
    let login = server.login_ref(&tmp.path().join("data"));
    std::fs::write(
        store::credential_path(&login).unwrap(),
        b"unreadable credential",
    )
    .unwrap();
    let ui = Ui::new();
    run_login(&server, &tmp, &ui).await.unwrap();
    assert!(
        ui.notices()
            .iter()
            .any(|n| matches!(n, Notice::Status(s) if s.contains("dashboard")))
    );
    assert!(access_token(&server.client(), &login, None).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn device_poll_interval_resets_after_transient_response() {
    let server = Server::start().await;
    server.polls(&["server_error", "authorization_pending"]);
    let mut login = DeviceLogin::start(&server).await;
    for secs in [1, 2] {
        let poll = login.poll_after(secs).await;
        login.keep_polling(poll).await;
    }
    let granted = login.poll_after(1).await;
    login.finish(granted).await.unwrap();
}

struct LockQuestion {
    login: LoginRef,
    asked: AtomicBool,
}
#[async_trait::async_trait]
impl LoginUi for LockQuestion {
    async fn ask(&self, question: Question) -> bool {
        assert!(matches!(question, Question::RemoveProvider { .. }));
        let _guard = tokio::time::timeout(Duration::from_secs(30), store::lock(&self.login))
            .await
            .expect("logout must release credential lock before prompting")
            .unwrap();
        self.asked.store(true, Ordering::SeqCst);
        true
    }
    fn notice(&self, _: Notice) {}
    fn open_browser(&self, _: &str) -> bool {
        false
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn logout_releases_lock_before_removal_question() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    run_login(&server, &tmp, &Ui::new()).await.unwrap();
    let ui = LockQuestion {
        login: server.login_ref(&tmp.path().join("data")),
        asked: AtomicBool::new(false),
    };
    let outcome = logout(
        &server.client(),
        LogoutRequest {
            provider_id: None,
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
        },
        &ui,
    )
    .await
    .unwrap();
    assert!(ui.asked.load(Ordering::SeqCst) && outcome.provider_removed);
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn unavailable_keychain_still_offers_provider_removal_and_reports_remaining_item() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    run_login(&server, &tmp, &Ui::new()).await.unwrap();
    let ui = Ui::new();
    let outcome = session::logout_with_stores(
        &server.client(),
        LogoutRequest {
            provider_id: None,
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
        },
        &ui,
        |reference, _| Ok(vec![store::backend(reference)?, Box::new(UnavailableStore)]),
    )
    .await
    .unwrap();
    assert!(!outcome.credential_deleted && outcome.provider_removed && outcome.revoked);
    assert!(
        ui.questions()
            .iter()
            .any(|q| matches!(q, Question::RemoveProvider { .. }))
    );
    let notices = ui.notices();
    assert!(notices.iter().any(|n| matches!(n, Notice::Status(s) if s.contains("keychain item could not be removed") && s.contains("unlock the keychain") && s.contains("dashboard"))));
    assert!(
        !notices
            .iter()
            .any(|n| matches!(n, Notice::Status(s) if s.contains("could not revoke")))
    );
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn malformed_provider_logout_recovers_credential_and_revokes_its_own_origin() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    run_login(&server, &tmp, &Ui::new()).await.unwrap();
    std::fs::write(
        tmp.path().join("config/providers/wsmp.json"),
        b"malformed provider",
    )
    .unwrap();
    let outcome = session::logout_with_stores(
        &server.client(),
        LogoutRequest {
            provider_id: None,
            config_dir: tmp.path().join("config"),
            data_dir: tmp.path().join("data"),
        },
        &Ui::new(),
        |reference, recover| {
            assert!(recover);
            Ok(vec![store::backend(reference)?])
        },
    )
    .await
    .unwrap();
    assert!(outcome.revoked && outcome.credential_deleted && outcome.provider_removed);
    assert!(server.saw_revocation("refresh-secret-0"));
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires Linux Secret Service")]
async fn secret_service_provider_recovery_when_enabled() {
    if std::env::var("COCKPIT_CODE_TEST_SECRET_SERVICE").as_deref() != Ok("1") {
        return;
    }
    for malformed in [false, true] {
        let server = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let file = seed(&server, tmp.path(), 600).await;
        let credential = store::backend(&file)
            .unwrap()
            .load()
            .await
            .unwrap()
            .unwrap();
        let id = format!("test-recovery-{}", std::process::id());
        let login = LoginRef::new(
            &id,
            tmp.path(),
            code_config::ProviderAuth {
                kind: code_config::AuthKind::Wsmp,
                origin: server.origin(),
                store: CredentialStoreKind::Keychain,
            },
        );
        let backend = store::backend(&login).unwrap();
        backend.save(&credential).await.unwrap();
        let config = tmp.path().join("config");
        if malformed {
            std::fs::create_dir_all(config.join("providers")).unwrap();
            std::fs::write(config.join(format!("providers/{id}.json")), b"malformed").unwrap();
        }
        let outcome = logout(
            &server.client(),
            LogoutRequest {
                provider_id: Some(id),
                config_dir: config,
                data_dir: tmp.path().to_owned(),
            },
            &Ui::new(),
        )
        .await
        .unwrap();
        assert!(outcome.revoked && outcome.credential_deleted);
        assert!(backend.load().await.unwrap().is_none());
        assert!(server.saw_revocation("refresh-secret-0"));
    }
}

#[cfg(windows)]
#[derive(Clone)]
struct MemoryStore(Arc<tokio::sync::Mutex<Option<Credential>>>);
#[cfg(windows)]
#[async_trait::async_trait]
impl CredentialStore for MemoryStore {
    async fn load(&self) -> Result<Option<Credential>, LoginError> {
        Ok(self.0.lock().await.clone())
    }
    async fn save(&self, credential: &Credential) -> Result<(), LoginError> {
        *self.0.lock().await = Some(credential.clone());
        Ok(())
    }
    async fn delete(&self) -> Result<(), LoginError> {
        *self.0.lock().await = None;
        Ok(())
    }
}

async fn transaction_stores(
    server: &Server,
    data: &std::path::Path,
) -> (Box<dyn CredentialStore>, Box<dyn CredentialStore>) {
    #[cfg(not(windows))]
    {
        let login = seed(server, data, 600).await;
        (
            store::backend(&login).unwrap(),
            store::backend(&login).unwrap(),
        )
    }
    #[cfg(windows)]
    {
        let _ = data;
        let store = MemoryStore(Arc::new(tokio::sync::Mutex::new(Some(
            test_credential(server, 600).await,
        ))));
        (Box::new(store.clone()), Box::new(store))
    }
}

#[tokio::test]
async fn provider_eexist_after_save_rolls_back_same_location_without_delete() {
    let old = Server::start().await;
    let new = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let (backend, previous_backend) = transaction_stores(&old, tmp.path()).await;
    let previous = backend.load().await.unwrap().unwrap();
    let original = (previous, previous_backend, false);
    let instance = instance(&new).await;
    let tokens = serde_json::from_value(json!({"access_token":"new-access", "refresh_token":"new-refresh", "token_type":"Bearer", "expires_in":600})).unwrap();
    let credential = Credential::new(&instance, tokens).unwrap();
    let config = tmp.path().join("config");
    std::fs::create_dir_all(config.join("providers")).unwrap();
    let path = config.join("providers/wsmp.json");
    std::fs::write(&path, b"concurrent provider").unwrap();
    let error = session::install(
        backend.as_ref(),
        &credential,
        Some(&original),
        provider::write(
            &config,
            tmp.path(),
            "wsmp",
            &instance,
            CredentialStoreKind::File,
            Default::default(),
            None,
        ),
    )
    .await
    .unwrap_err();
    assert!(matches!(error, LoginError::Config(_)));
    assert!(
        backend
            .load()
            .await
            .unwrap()
            .unwrap()
            .rejects(&Secret::new("access-secret-0"))
    );
    assert_eq!(std::fs::read(path).unwrap(), b"concurrent provider");
}

struct RefuseRestore {
    inner: Box<dyn CredentialStore>,
    deletes: Arc<std::sync::atomic::AtomicUsize>,
}
#[async_trait::async_trait]
impl CredentialStore for RefuseRestore {
    async fn load(&self) -> Result<Option<Credential>, LoginError> {
        self.inner.load().await
    }
    async fn save(&self, _: &Credential) -> Result<(), LoginError> {
        Err(LoginError::Store("injected restoration failure".into()))
    }
    async fn delete(&self) -> Result<(), LoginError> {
        self.deletes.fetch_add(1, Ordering::SeqCst);
        self.inner.delete().await
    }
}
#[tokio::test]
async fn failed_same_location_restore_never_deletes_the_credential() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let (backend, previous_backend) = transaction_stores(&server, tmp.path()).await;
    let credential = backend.load().await.unwrap().unwrap();
    let deletes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let failing: Box<dyn CredentialStore> = Box::new(RefuseRestore {
        inner: previous_backend,
        deletes: deletes.clone(),
    });
    let previous = (credential.clone(), failing, false);
    let result: Result<(), _> =
        session::install(backend.as_ref(), &credential, Some(&previous), async {
            Err(LoginError::Config("injected publication failure".into()))
        })
        .await;
    assert!(result.is_err());
    assert!(backend.load().await.unwrap().is_some());
    assert_eq!(deletes.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn successful_revocation_is_not_reported_as_failed_when_old_store_cleanup_fails() {
    let server = Server::start().await;
    let credential = test_credential(&server, 600).await;
    let (revoke_failed, cleanup_failed) = session::retire_previous(
        (credential, Box::new(UnavailableStore), true),
        &server.client(),
    )
    .await;
    assert!(!revoke_failed && cleanup_failed);
    assert!(server.saw_revocation("refresh-secret-0"));
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn reject_validates_token_destination_before_revoking() {
    let server = Server::start().await;
    let other = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 600).await;
    let path = store::credential_path(&login).unwrap();
    let mut value: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    value["revocationEndpoint"] = format!("{}/api/auth/oauth2/revoke", other.origin()).into();
    std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
    assert!(matches!(
        reject(&server.client(), &login, &Secret::new("access-secret-0")).await,
        Err(TokenError::Store(_))
    ));
    assert_eq!(other.count("/api/auth/oauth2/revoke"), 0);
    assert!(path.exists());
}

#[tokio::test(start_paused = true)]
async fn device_issued_grant_is_accepted_when_response_straddles_local_deadline() {
    let server = Server::start().await;
    server.set_device(json!({"device_code":"device-secret", "user_code":"WDJB-MJHT", "verification_uri":format!("{}/device",server.origin()), "expires_in":2, "interval":1}));
    let mut login = DeviceLogin::start(&server).await;
    let issued = login.poll_after(1).await;
    // The code expired half a second ago when the answer comes.
    tokio::time::advance(Duration::from_millis(1500)).await;
    let mut grant = login.finish(issued).await.unwrap();
    assert_eq!(server.count("/api/auth/oauth2/revoke"), 0);
    grant.revoke().await;
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn normal_process_exit_drains_refresh_before_runtime_shutdown() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 30).await;
    let mut refreshes = server.hold("/api/auth/oauth2/token");
    let mut process = TokenProcess::spawn(&server, tmp.path(), &[("WSMP_TEST_DRAIN_EXIT", "1")]);
    let answer = refreshes.arrival().await;
    process.close_input();
    process.reaches(DRAINING).await;
    answer.release();
    process.succeeds().await;
    assert!(
        store::backend(&login)
            .unwrap()
            .load()
            .await
            .unwrap()
            .unwrap()
            .rejects(&Secret::new("access-secret-1"))
    );
    assert_eq!(server.refresh_count(), 1);
}

struct DeleteFailure(Box<dyn CredentialStore>);
#[async_trait::async_trait]
impl CredentialStore for DeleteFailure {
    async fn load(&self) -> Result<Option<Credential>, LoginError> {
        self.0.load().await
    }
    async fn save(&self, credential: &Credential) -> Result<(), LoginError> {
        self.0.save(credential).await
    }
    async fn delete(&self) -> Result<(), LoginError> {
        Err(LoginError::Store(
            "unlock the keychain and retry logout".into(),
        ))
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn reject_preserves_deletion_failure_message_after_best_effort_revocation() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 600).await;
    let backend = DeleteFailure(store::backend(&login).unwrap());
    let _guard = store::lock(&login).await.unwrap();
    let error = tokens::reject_locked(
        &server.client(),
        &login,
        &Secret::new("access-secret-0"),
        &backend,
    )
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "unlock the keychain and retry logout");
    assert!(backend.load().await.unwrap().is_some());
    assert!(server.saw_revocation("refresh-secret-0"));
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn grace_recovery_in_another_process_never_revokes_pending_rotation() {
    // Pending rotations are process-wide, and other tests' drains would save
    // this one first; run the scenario alone in a fresh process.
    if std::env::var_os("WSMP_TEST_GRACE_ALONE").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "security_tests::lifecycle::grace_recovery_in_another_process_never_revokes_pending_rotation",
                "--nocapture",
            ])
            .env("WSMP_TEST_GRACE_ALONE", "1")
            .output()
            .unwrap();
        let output = String::from_utf8_lossy(&status.stdout);
        assert!(status.status.success(), "{output}");
        assert!(output.contains("1 passed"), "{output}");
        return;
    }
    for shutdown in [false, true] {
        let server = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let login = seed(&server, tmp.path(), 30).await;
        let backend = FailOnce {
            inner: store::backend(&login).unwrap(),
            fail: AtomicBool::new(true),
        };
        let guard = store::lock(&login).await.unwrap();
        // The rotation reached the server; only saving it failed.
        let failed = tokens::refresh_locked(&server.client(), &login, None, &backend).await;
        assert!(
            matches!(&failed, Err(TokenError::Store(_))),
            "{:?}",
            failed.map(|_| ())
        );
        assert_eq!(server.refresh_count(), 1);
        drop(guard);
        TokenProcess::spawn(&server, tmp.path(), &[])
            .succeeds()
            .await;
        if shutdown {
            drain(Duration::from_secs(3)).await;
        }
        let token = access_token(&server.client(), &login, None).await.unwrap();
        assert!(token == Secret::new("access-secret-1"));
        assert_eq!(server.refresh_count(), 2);
        assert_eq!(server.count("/api/auth/oauth2/revoke"), 0);
        assert!(backend.load().await.unwrap().unwrap().rejects(&token));
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn http_login_discovery_refresh_models_and_revoke_bypass_supplied_proxy() {
    let server = Server::start().await;
    let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{}", proxy.local_addr().unwrap())).unwrap())
        .build()
        .unwrap();
    let recorded = Arc::new(AtomicBool::new(false));
    let seen = recorded.clone();
    let recorder = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        loop {
            let (mut socket, _) = proxy.accept().await.unwrap();
            seen.store(true, Ordering::SeqCst);
            let mut request = [0; 4096];
            let _ = socket.read(&mut request).await;
            let _ = socket.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").await;
        }
    });
    let tmp = tempfile::tempdir().unwrap();
    let result = session::login_inner(
        &client,
        request(&server, &tmp),
        &Ui::new(),
        &CancellationToken::new(),
        Some((CredentialStoreKind::File, Flow::Device)),
    )
    .await;
    assert!(
        !recorded.load(Ordering::SeqCst),
        "loopback origin must bypass supplied proxy"
    );
    result.unwrap();
    let login = server.login_ref(&tmp.path().join("data"));
    let old = access_token(&client, &login, None).await.unwrap();
    let rotated = access_token(&client, &login, Some(&old)).await.unwrap();
    reject(&client, &login, &rotated).await.unwrap();
    assert!(
        !recorded.load(Ordering::SeqCst),
        "OAuth and model requests must bypass supplied proxy"
    );
    recorder.abort();
    for path in [
        "/.well-known/wsmp-model-api",
        "/.well-known/oauth-authorization-server/api/auth",
        "/api/auth/device/code",
        "/api/auth/oauth2/token",
        "/v1/models",
        "/api/auth/oauth2/revoke",
    ] {
        assert!(server.count(path) > 0);
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn separate_process_logout_and_relogin_invalidate_cached_token() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    for action in ["delete", "replace"] {
        let login = seed(&server, tmp.path(), 600).await;
        let old = access_token(&server.client(), &login, None).await.unwrap();
        TokenProcess::spawn(&server, tmp.path(), &[("WSMP_TEST_MUTATE", action)])
            .succeeds()
            .await;
        let token = access_token(&server.client(), &login, None).await;
        if action == "delete" {
            assert!(matches!(token, Err(TokenError::LoggedOut { .. })));
        } else {
            assert!(token.unwrap() != old);
        }
    }
    assert_eq!(server.refresh_count(), 0);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn the_prior_refresh_token_recovers_a_rotation_only_within_the_servers_grace() {
    let server = Server::start().await;
    // Three copies of one login: the first rotates it, the others hold the prior token.
    let copies = [(); 3].map(|()| tempfile::tempdir().unwrap());
    let mut logins = Vec::new();
    for copy in &copies {
        logins.push(seed(&server, copy.path(), 30).await);
    }
    let client = server.client();
    let rotated = access_token(&client, &logins[0], None).await.unwrap();
    server.advance(Duration::from_secs(29));
    let recovered = access_token(&client, &logins[1], None).await.unwrap();
    assert!(recovered == rotated && recovered == Secret::new("access-secret-1"));
    server.advance(Duration::from_secs(1));
    assert!(matches!(
        access_token(&client, &logins[2], None).await,
        Err(TokenError::LoggedOut { .. })
    ));
    assert_eq!(server.refresh_count(), 3);
}

/// A recovered credential opens a store only for the exact origin and provider it is
/// valid for, whichever store it came from.
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn recovery_validates_a_credential_before_it_opens_either_store() {
    let server = Server::start().await;
    let good = serde_json::to_value(test_credential(&server, 600).await).unwrap();
    let elsewhere = "https://elsewhere.invalid";
    let bad = [
        ("version", json!(2)),
        ("origin", json!(elsewhere)),
        ("origin", json!(format!("{}/", server.origin()))),
        ("clientId", json!("other")),
        ("tokenEndpoint", json!(format!("{elsewhere}/token"))),
        ("revocationEndpoint", json!(format!("{elsewhere}/revoke"))),
        ("refreshToken", json!("")),
        ("accessToken", json!("")),
    ];
    for kind in [CredentialStoreKind::File, CredentialStoreKind::Keychain] {
        let tmp = tempfile::tempdir().unwrap();
        let open = |value: &Value, id: &str| {
            let credential: Credential = serde_json::from_value(value.clone()).unwrap();
            store::recovery_backend(&credential, id, tmp.path(), kind)
        };
        for (field, wrong) in &bad {
            let mut value = good.clone();
            value[*field] = wrong.clone();
            let error = open(&value, "wsmp").err().expect(field);
            assert!(error.to_string().contains("does not match this provider"));
        }
        assert!(open(&good, "../wsmp").is_err());
        // Opening the keychain store creates this directory.
        assert!(!tmp.path().join("credentials").exists());
        assert!(open(&good, "wsmp").is_ok());
        assert_eq!(
            tmp.path().join("credentials").exists(),
            kind == CredentialStoreKind::Keychain
        );
    }

    // The file store it selects is the one of that login.
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 600).await;
    let credential = store::backend(&login).unwrap().load().await.unwrap();
    let selected = store::recovery_backend(
        &credential.unwrap(),
        "wsmp",
        tmp.path(),
        CredentialStoreKind::File,
    )
    .unwrap();
    selected.delete().await.unwrap();
    assert!(!store::credential_path(&login).unwrap().exists());
}
