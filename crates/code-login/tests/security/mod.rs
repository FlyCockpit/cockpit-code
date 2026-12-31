mod lifecycle;
mod regressions;
#[path = "../support/mod.rs"]
pub(crate) mod support;
use crate::{
    store::{self, Credential, CredentialStore},
    *,
};
use code_config::{AuthKind, CredentialStoreKind, LoginRef, ProviderAuth};
use serde_json::{Value, json};
use std::{future::Future, sync::Arc, time::Duration};
use support::{Server, Ui};
use tokio_util::sync::CancellationToken;

async fn instance(server: &Server) -> Instance {
    discover(&server.client(), &parse_instance(&server.origin()).unwrap())
        .await
        .unwrap()
}
async fn test_credential(server: &Server, expires: u64) -> Credential {
    let instance = instance(server).await;
    let response = serde_json::from_value(json!({"access_token":"access-secret-0","refresh_token":"refresh-secret-0","token_type":"Bearer","expires_in":expires,"scope":"models:invoke offline_access"})).unwrap();
    Credential::new(&instance, response).unwrap()
}
async fn seed(server: &Server, data: &std::path::Path, expires: u64) -> LoginRef {
    let credential = test_credential(server, expires).await;
    let login = server.login_ref(data);
    store::backend(&login)
        .unwrap()
        .save(&credential)
        .await
        .unwrap();
    login
}
fn request(server: &Server, tmp: &tempfile::TempDir) -> LoginRequest {
    LoginRequest {
        instance: server.origin(),
        force_device: true,
        provider_id: None,
        config_dir: tmp.path().join("config"),
        data_dir: tmp.path().join("data"),
        machine_name: Some("test machine".into()),
    }
}
async fn run_login(
    server: &Server,
    tmp: &tempfile::TempDir,
    ui: &Ui,
) -> Result<LoginOutcome, LoginError> {
    crate::session::login_inner(
        &server.client(),
        request(server, tmp),
        ui,
        &CancellationToken::new(),
        Some((CredentialStoreKind::File, Flow::Device)),
    )
    .await
}

/// A device login on a paused clock that only the test moves. Tokio by itself moves a
/// paused clock past every wait for a socket, but not while a blocking task runs.
struct DeviceLogin<'a> {
    server: &'a Server,
    task: tokio::task::JoinHandle<Result<flow::Grant, LoginError>>,
    polls: support::Held,
    /// How often the login has had to wait. Between two polls it waits twice: for the
    /// answer, then for the interval.
    waits: tokio::sync::watch::Receiver<usize>,
    _clock: std::sync::mpsc::Sender<()>,
}
impl<'a> DeviceLogin<'a> {
    /// Returns when the login waits to poll for the first time.
    async fn start(server: &'a Server) -> Self {
        let (clock, released) = std::sync::mpsc::channel();
        // A stuck test gets its clock, and with it its timeouts, back.
        tokio::task::spawn_blocking(move || {
            let _ = released.recv_timeout(Duration::from_secs(20));
        });
        let polls = server.hold("/api/auth/oauth2/token");
        let instance = instance(server).await;
        let client = server.client();
        let ui = Arc::new(Ui::new());
        let shown = ui.clone();
        let (waited, mut waits) = tokio::sync::watch::channel(0);
        let task = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            let login = flow::authorize(&client, &instance, Flow::Device, "machine", &*ui, &cancel);
            tokio::pin!(login);
            std::future::poll_fn(|cx| {
                let poll = login.as_mut().poll(cx);
                if poll.is_pending() {
                    waited.send_modify(|waits| *waits += 1);
                }
                poll
            })
            .await
        });
        // The code is shown and the wait for the interval begins in one step.
        waits
            .wait_for(|_| !shown.notices().is_empty())
            .await
            .unwrap();
        Self {
            server,
            task,
            polls,
            waits,
            _clock: clock,
        }
    }
    /// The next poll, which must come exactly `secs` after the login began to wait.
    async fn poll_after(&mut self, secs: u64) -> support::Answer {
        let seen = self.server.count("/api/auth/oauth2/token");
        let start = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_secs(secs) - Duration::from_millis(1)).await;
        // A whole exchange, so that a poll sent too early has arrived before it ends.
        instance(self.server).await;
        assert_eq!(self.server.count("/api/auth/oauth2/token"), seen);
        tokio::time::advance(Duration::from_millis(1)).await;
        let poll = self.polls.arrival().await;
        // A late poll arrives only after the stuck test got its clock back.
        assert_eq!(start.elapsed(), Duration::from_secs(secs));
        poll
    }
    /// Answers a poll that does not end the login; returns when the next wait begins.
    async fn keep_polling(&mut self, poll: support::Answer) {
        let before = *self.waits.borrow();
        poll.release();
        self.waits.wait_for(|waits| *waits > before).await.unwrap();
    }
    async fn finish(self, poll: support::Answer) -> Result<flow::Grant, LoginError> {
        poll.release();
        self.task.await.unwrap()
    }
}

#[cfg(windows)]
#[tokio::test]
async fn windows_credential_operations_fail_before_network_or_storage_access() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let req = request(&server, &tmp);
    let reference = server.login_ref(&req.data_dir);
    let path = store::credential_path(&reference).unwrap();
    let marker = path.with_extension("gen");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"existing file").unwrap();
    std::fs::write(&marker, [42; 32]).unwrap();

    let expected = store::require_supported().unwrap_err().to_string();
    assert!(expected.contains("credential storage is unavailable on Windows"));
    let client = server.client();
    let ui = Ui::new();
    let logout_request = LogoutRequest {
        provider_id: None,
        config_dir: req.config_dir.clone(),
        data_dir: req.data_dir.clone(),
    };
    let config = req.config_dir.clone();
    let results = [
        login(&client, req, &ui, &CancellationToken::new())
            .await
            .unwrap_err()
            .to_string(),
        logout(&client, logout_request, &ui)
            .await
            .unwrap_err()
            .to_string(),
        access_token(&client, &reference, None)
            .await
            .unwrap_err()
            .to_string(),
        reject(&client, &reference, &Secret::new("unused"))
            .await
            .unwrap_err()
            .to_string(),
        describe(&reference).await,
    ];
    assert!(results.iter().all(|message| message == &expected));
    assert!(store::generation(&reference).await.is_none());
    assert!(ui.questions().is_empty() && ui.notices().is_empty());
    assert_eq!(server.count("/.well-known/wsmp-model-api"), 0);
    assert_eq!(server.count("/api/auth/oauth2/token"), 0);
    assert_eq!(server.count("/api/auth/oauth2/revoke"), 0);
    assert_eq!(std::fs::read(&path).unwrap(), b"existing file");
    assert_eq!(std::fs::read(marker).unwrap(), [42; 32]);
    assert!(!path.with_extension("lock").exists());
    assert!(!config.exists());
}

#[tokio::test]
async fn discovery_rejects_off_origin_marker_issuer_and_disabled_oauth() {
    for case in 0..9 {
        let server = Server::start().await;
        let mut marker = server.marker();
        let mut metadata = server.metadata();
        match case {
            0 => marker["service"] = "other".into(),
            1 => marker["origin"] = "https://elsewhere.invalid".into(),
            2 => marker["modelApiBaseUrl"] = "https://elsewhere.invalid/v1".into(),
            3 => {
                marker["oauth"]["authorizationServerMetadataUrl"] =
                    "https://elsewhere.invalid/metadata".into()
            }
            4 => metadata["issuer"] = server.origin().into(),
            5 => metadata["token_endpoint"] = "https://elsewhere.invalid/token".into(),
            6 => marker["version"] = 2.into(),
            7 => marker["oauth"] = Value::Null,
            _ => metadata["code_challenge_methods_supported"] = json!(["plain"]),
        }
        server.set_marker(marker);
        server.set_metadata(metadata);
        let result = discover(&server.client(), &parse_instance(&server.origin()).unwrap()).await;
        assert!(result.is_err());
        if case == 6 {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("update cockpit-code")
            );
        } else if case == 7 {
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("create an API key")
            );
        }
    }
}

fn browser_ui(server: Arc<Server>, bad_state: bool) -> Ui {
    let shared = server;
    Ui::new().with_browser(move |url| {
        shared.expect_authorize(url);
        let url = url::Url::parse(url).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        let mut callback = url::Url::parse(query.get("redirect_uri").unwrap()).unwrap();
        callback.query_pairs_mut().extend_pairs([
            ("code", "authorization-secret"),
            (
                "state",
                if bad_state {
                    "wrong-state"
                } else {
                    query.get("state").unwrap()
                },
            ),
            ("iss", &format!("{}/api/auth", shared.origin())),
        ]);
        let client = shared.client();
        let mut valid = callback.clone();
        valid.query_pairs_mut().clear().extend_pairs([
            ("code", "authorization-secret"),
            ("state", query.get("state").unwrap().as_str()),
            ("iss", &format!("{}/api/auth", shared.origin())),
        ]);
        tokio::spawn(async move {
            let response = client.get(callback).send().await.unwrap();
            if bad_state {
                assert_eq!(response.status(), 404);
                client.get(valid).send().await.unwrap();
            }
        });
    })
}

#[tokio::test]
async fn loopback_pkce_resource_and_state_checks() {
    for bad_state in [false, true] {
        let server = Arc::new(Server::start().await);
        let instance = instance(&server).await;
        let ui = browser_ui(server.clone(), bad_state);
        let result = flow::authorize(
            &server.client(),
            &instance,
            Flow::Loopback,
            "machine",
            &ui,
            &CancellationToken::new(),
        )
        .await;
        assert!(result.unwrap().credential().current(None).is_some());
        assert_eq!(server.count("/api/auth/oauth2/token"), 1);
        assert!(
            ui.notices()
                .iter()
                .any(|notice| matches!(notice, Notice::Browser { opened: false, .. }))
        );
    }
}

#[tokio::test]
async fn device_pending_success_and_never_shows_complete_uri() {
    let server = Server::start().await;
    server.polls(&["authorization_pending"]);
    let instance = instance(&server).await;
    let ui = Ui::new();
    assert!(
        flow::authorize(
            &server.client(),
            &instance,
            Flow::Device,
            "machine",
            &ui,
            &CancellationToken::new()
        )
        .await
        .is_ok()
    );
    let notices = ui.notices();
    assert_eq!(notices.len(), 1);
    assert!(
        matches!(&notices[0], Notice::DeviceCode { verification_uri, user_code, .. } if verification_uri == &format!("{}/device", server.origin()) && user_code == "WDJB-MJHT")
    );
    assert!(!format!("{notices:?}").contains("NEVER-SHOW"));
    assert_eq!(server.count("/api/auth/oauth2/token"), 2);
}
#[tokio::test(start_paused = true)]
async fn device_slow_down_increases_interval() {
    let server = Server::start().await;
    server.polls(&["slow_down"]);
    let mut login = DeviceLogin::start(&server).await;
    let slow_down = login.poll_after(1).await;
    login.keep_polling(slow_down).await;
    let granted = login.poll_after(6).await;
    assert!(login.finish(granted).await.is_ok());
}
#[tokio::test]
async fn device_denial_expiry_invalid_grant_and_cancel() {
    for code in ["access_denied", "expired_token", "invalid_grant"] {
        let server = Server::start().await;
        server.polls(&[code]);
        let instance = instance(&server).await;
        let result = flow::authorize(
            &server.client(),
            &instance,
            Flow::Device,
            "machine",
            &Ui::new(),
            &CancellationToken::new(),
        )
        .await;
        assert!(matches!(
            (code, result),
            ("access_denied", Err(LoginError::Denied(_)))
                | ("expired_token", Err(LoginError::TimedOut(_)))
                | ("invalid_grant", Err(LoginError::Protocol(_)))
        ));
    }
    let server = Server::start().await;
    server.set_device(json!({"device_code":"device-secret","user_code":"WDJB-MJHT","verification_uri":format!("{}/device",server.origin()),"expires_in":0,"interval":1}));
    let instance = instance(&server).await;
    assert!(matches!(
        flow::authorize(
            &server.client(),
            &instance,
            Flow::Device,
            "machine",
            &Ui::new(),
            &CancellationToken::new()
        )
        .await,
        Err(LoginError::TimedOut(_))
    ));
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert!(matches!(
        flow::authorize(
            &server.client(),
            &instance,
            Flow::Device,
            "machine",
            &Ui::new(),
            &cancel
        )
        .await,
        Err(LoginError::Cancelled)
    ));
}
#[tokio::test]
async fn device_off_origin_and_disabled_refused() {
    let server = Server::start().await;
    server.set_device(json!({"device_code":"device-secret","user_code":"WDJB-MJHT","verification_uri":"https://elsewhere.invalid/device","expires_in":600}));
    let discovered = instance(&server).await;
    let ui = Ui::new();
    assert!(
        flow::authorize(
            &server.client(),
            &discovered,
            Flow::Device,
            "machine",
            &ui,
            &CancellationToken::new()
        )
        .await
        .is_err()
    );
    assert!(ui.notices().is_empty());
    let mut marker = server.marker();
    marker["oauth"]["deviceAuthorization"] = false.into();
    server.set_marker(marker);
    let discovered = instance(&server).await;
    let count = server.count("/api/auth/device/code");
    let error = flow::authorize(
        &server.client(),
        &discovered,
        Flow::Device,
        "machine",
        &ui,
        &CancellationToken::new(),
    )
    .await
    .err()
    .unwrap();
    assert!(error.to_string().contains("admin turned device login off"));
    assert_eq!(server.count("/api/auth/device/code"), count);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn refresh_before_expiry_rejected_and_newer_token() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 30).await;
    let first = access_token(&server.client(), &login, None).await.unwrap();
    assert!(first.expose() == "access-secret-1");
    let path = store::credential_path(&login).unwrap();
    let mut stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    stored["accessExpiresAt"] = (store::now() + 30).into();
    std::fs::write(path, serde_json::to_vec(&stored).unwrap()).unwrap();
    let newer = access_token(
        &server.client(),
        &login,
        Some(&Secret::new("access-secret-0")),
    )
    .await
    .unwrap();
    assert!(newer == first);
    assert_eq!(server.refresh_count(), 1);
    let second = access_token(&server.client(), &login, Some(&first))
        .await
        .unwrap();
    assert!(second.expose() == "access-secret-2");
    assert_eq!(server.refresh_count(), 2);
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn refresh_single_flight_with_process_and_file_locks() {
    for bypass_process_mutex in [false, true] {
        let server = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let login = seed(&server, tmp.path(), 30).await;
        let call = |login: LoginRef, client: reqwest::Client| async move {
            if bypass_process_mutex {
                let _file = store::lock_file(&login).await?;
                let backend = store::backend(&login).unwrap();
                crate::tokens::refresh_locked(&client, &login, None, backend.as_ref())
                    .await
                    .map(|(token, _)| token)
            } else {
                access_token(&client, &login, None).await
            }
        };
        let a = tokio::spawn(call(login.clone(), server.client()));
        let b = tokio::spawn(call(login, server.client()));
        let (a, b) = tokio::join!(a, b);
        assert!(a.unwrap().is_ok() && b.unwrap().is_ok());
        assert_eq!(server.refresh_count(), 1);
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn invalid_grant_deletes_and_missing_never_calls_network() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 30).await;
    server.invalid_refresh();
    assert!(matches!(
        access_token(&server.client(), &login, None).await,
        Err(TokenError::LoggedOut { .. })
    ));
    assert!(!store::credential_path(&login).unwrap().exists());
    assert!(matches!(
        access_token(&server.client(), &login, None).await,
        Err(TokenError::LoggedOut { .. })
    ));
    assert_eq!(server.refresh_count(), 1);
    let empty = tempfile::tempdir().unwrap();
    assert!(matches!(
        access_token(&server.client(), &server.login_ref(empty.path()), None).await,
        Err(TokenError::LoggedOut { .. })
    ));
    assert_eq!(server.refresh_count(), 1);
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn refresh_missing_rotation_and_retryable_errors_preserve_credential() {
    for status in [None, Some(429), Some(500)] {
        let server = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let login = seed(&server, tmp.path(), 30).await;
        let path = store::credential_path(&login).unwrap();
        let before = std::fs::read(&path).unwrap();
        match status {
            Some(status) => server.token_failure(status),
            None => server.missing_refresh(),
        }
        assert!(matches!(
            access_token(&server.client(), &login, None).await,
            Err(TokenError::Unavailable(_))
        ));
        assert!(std::fs::read(path).unwrap() == before);
    }
}
struct FailingSave {
    inner: Box<dyn CredentialStore>,
}
#[async_trait::async_trait]
impl CredentialStore for FailingSave {
    async fn load(&self) -> Result<Option<Credential>, LoginError> {
        self.inner.load().await
    }
    async fn save(&self, _: &Credential) -> Result<(), LoginError> {
        Err(LoginError::Store("injected save failure".into()))
    }
    async fn delete(&self) -> Result<(), LoginError> {
        self.inner.delete().await
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn rotation_save_failure_never_returns_token() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 30).await;
    let before = std::fs::read(store::credential_path(&login).unwrap()).unwrap();
    let failing = FailingSave {
        inner: store::backend(&login).unwrap(),
    };
    let _guard = store::lock_file(&login).await.unwrap();
    assert!(matches!(
        crate::tokens::refresh_locked(&server.client(), &login, None, &failing).await,
        Err(TokenError::Store(_))
    ));
    assert_eq!(server.refresh_count(), 1);
    assert!(std::fs::read(store::credential_path(&login).unwrap()).unwrap() == before);
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn tampered_origin_and_endpoint_never_send_tokens() {
    for field in ["origin", "tokenEndpoint", "revocationEndpoint"] {
        let server = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let login = seed(&server, tmp.path(), 30).await;
        let path = store::credential_path(&login).unwrap();
        let mut json: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        json[field] = "https://elsewhere.invalid/secret".into();
        std::fs::write(path, serde_json::to_vec(&json).unwrap()).unwrap();
        assert!(matches!(
            access_token(&server.client(), &login, None).await,
            Err(TokenError::Store(_))
        ));
        assert_eq!(server.refresh_count(), 0);
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn login_refresh_logout_and_no_secret_in_config() {
    for remove in [true, false] {
        let server = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let ui = if remove {
            Ui::new()
        } else {
            Ui::new().keep_provider()
        };
        let outcome = run_login(&server, &tmp, &ui).await.unwrap();
        assert_eq!(outcome.provider_id, "wsmp");
        assert_eq!(
            outcome.models,
            vec!["kapic/deepseek-v41-flash-uncensored", "minimal"]
        );
        let config = tmp.path().join("config");
        let data = tmp.path().join("data");
        let provider_path = config.join("providers/wsmp.json");
        let value: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
        assert_eq!(
            value["auth"],
            json!({"type":"wsmp","origin":server.origin(),"store":"file"})
        );
        assert_eq!(
            value["models"]["minimal"]["capabilities"],
            json!({"input":["text"],"output":["text"],"tools":true})
        );
        assert_eq!(
            value["models"]["kapic/deepseek-v41-flash-uncensored"]["capabilities"],
            json!({"input":["text","image"],"output":["text"],"tools":true})
        );
        assert_eq!(
            value["models"]["kapic/deepseek-v41-flash-uncensored"]["contextWindow"],
            131072
        );
        assert_eq!(
            value["models"]["kapic/deepseek-v41-flash-uncensored"]["maxOutputTokens"],
            16384
        );
        assert_eq!(
            value["models"]["kapic/deepseek-v41-flash-uncensored"]["reasoning"],
            json!({"efforts":["none","low","high","max"],"default":"high"})
        );
        let login = server.login_ref(&data);
        assert!(describe(&login).await.ends_with(", present"));
        assert_no_secret(tmp.path(), &store::credential_path(&login).unwrap());
        access_token(
            &server.client(),
            &login,
            Some(&Secret::new("access-secret-0")),
        )
        .await
        .unwrap();
        assert_no_secret(tmp.path(), &store::credential_path(&login).unwrap());
        let outcome = logout(
            &server.client(),
            LogoutRequest {
                provider_id: None,
                config_dir: config,
                data_dir: data,
            },
            &ui,
        )
        .await
        .unwrap();
        assert!(outcome.revoked);
        assert_eq!(outcome.provider_removed, remove);
        assert!(server.saw_revocation("refresh-secret-1"));
        assert!(!store::credential_path(&login).unwrap().exists());
        assert_eq!(provider_path.exists(), !remove);
        assert!(describe(&login).await.contains("missing"));
        // Logout also drops this process's cached access token.
        assert!(matches!(
            access_token(&server.client(), &login, None).await,
            Err(TokenError::LoggedOut { .. })
        ));
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn fresh_token_is_cached_and_a_401_still_refreshes() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 30).await;
    let first = access_token(&server.client(), &login, None).await.unwrap();
    assert_eq!(server.refresh_count(), 1);
    // Served from the cache: even a missing credential file is not read.
    std::fs::rename(
        store::credential_path(&login).unwrap(),
        tmp.path().join("moved.json"),
    )
    .unwrap();
    assert_eq!(
        access_token(&server.client(), &login, None).await.unwrap(),
        first
    );
    std::fs::rename(
        tmp.path().join("moved.json"),
        store::credential_path(&login).unwrap(),
    )
    .unwrap();
    let second = access_token(&server.client(), &login, Some(&first))
        .await
        .unwrap();
    assert_ne!(second, first);
    assert_eq!(server.refresh_count(), 2);
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn replacing_a_logged_in_provider_revokes_its_old_grant() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    run_login(&server, &tmp, &Ui::new()).await.unwrap();
    let login = server.login_ref(&tmp.path().join("data"));
    access_token(
        &server.client(),
        &login,
        Some(&Secret::new("access-secret-0")),
    )
    .await
    .unwrap();
    assert!(!server.saw_revocation("refresh-secret-1"));
    let ui = Ui::new();
    run_login(&server, &tmp, &ui).await.unwrap();
    assert!(
        ui.questions()
            .iter()
            .any(|q| matches!(q, Question::ReplaceProvider { .. }))
    );
    assert!(server.saw_revocation("refresh-secret-1"));
    assert!(store::credential_path(&login).unwrap().exists());
}
fn assert_no_secret(path: &std::path::Path, credential: &std::path::Path) {
    for entry in std::fs::read_dir(path).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            assert_no_secret(&path, credential);
        } else if path != credential {
            let bytes = std::fs::read(path).unwrap();
            let contents = String::from_utf8_lossy(&bytes);
            assert!(!contents.contains("access-secret") && !contents.contains("refresh-secret"));
        }
    }
}
#[tokio::test]
async fn provider_id_collision_and_decline_before_authorization() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    let instance = instance(&server).await;
    std::fs::create_dir_all(config.join("providers")).unwrap();
    std::fs::write(
        config.join("providers/wsmp.json"),
        br#"{"auth":{"type":"wsmp","origin":"https://other.invalid","store":"file"}}"#,
    )
    .unwrap();
    let id = provider::choose_id(&config, &data, None, &instance, &Ui::new())
        .await
        .unwrap();
    assert_eq!(id.0, "wsmp-127-0-0-1");
    let ui = Ui::new().decline_replace();
    let mut req = request(&server, &tmp);
    req.provider_id = Some("wsmp".into());
    assert!(matches!(
        session::login_inner(
            &server.client(),
            req,
            &ui,
            &CancellationToken::new(),
            Some((CredentialStoreKind::File, Flow::Device))
        )
        .await,
        Err(LoginError::Cancelled)
    ));
    assert!(
        ui.questions()
            .iter()
            .any(|q| matches!(q, Question::ReplaceProvider { .. }))
    );
    assert_eq!(server.count("/api/auth/device/code"), 0);
    assert_eq!(server.count("/api/auth/oauth2/token"), 0);
    assert!(matches!(
        run_login(&server, &tmp, &Ui::new().decline_confirm()).await,
        Err(LoginError::Cancelled)
    ));
    assert_eq!(server.count("/api/auth/device/code"), 0);
}
#[tokio::test]
async fn failed_model_list_revokes_and_removes_saved_credential() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    server.models_fail();
    assert!(run_login(&server, &tmp, &Ui::new()).await.is_err());
    assert!(server.saw_revocation("refresh-secret-0"));
    assert!(!tmp.path().join("data/credentials/wsmp.json").exists());
    assert!(!tmp.path().join("config/providers/wsmp.json").exists());
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires Linux Secret Service")]
async fn secret_service_separates_data_directories_when_enabled() {
    if std::env::var("COCKPIT_CODE_TEST_SECRET_SERVICE").as_deref() != Ok("1") {
        eprintln!("skipping Secret Service round trip: set COCKPIT_CODE_TEST_SECRET_SERVICE=1");
        return;
    }
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let file = seed(&server, tmp.path(), 600).await;
    let credential = store::backend(&file)
        .unwrap()
        .load()
        .await
        .unwrap()
        .unwrap();
    let login = LoginRef::new(
        format!("test-{}", std::process::id()),
        tmp.path(),
        code_config::ProviderAuth {
            kind: code_config::AuthKind::Wsmp,
            origin: server.origin(),
            store: CredentialStoreKind::Keychain,
        },
    );
    let keychain = store::backend(&login).unwrap();
    keychain.save(&credential).await.unwrap();
    let loaded = keychain.load().await.unwrap().unwrap();
    assert!(loaded.current(None) == credential.current(None));
    let other_dir = tempfile::tempdir().unwrap();
    let other_login = LoginRef::new(
        login.provider_id(),
        other_dir.path(),
        code_config::ProviderAuth {
            kind: code_config::AuthKind::Wsmp,
            origin: server.origin(),
            store: CredentialStoreKind::Keychain,
        },
    );
    let other = store::backend(&other_login).unwrap();
    let mut different = credential.clone();
    different.rotate(serde_json::from_value(json!({"access_token":"access-secret-other", "refresh_token":"refresh-secret-other", "token_type":"Bearer", "expires_in":600, "scope":"models:invoke offline_access"})).unwrap()).unwrap();
    other.save(&different).await.unwrap();
    assert!(keychain.load().await.unwrap().unwrap().current(None) == credential.current(None));
    assert!(other.load().await.unwrap().unwrap().current(None) == different.current(None));
    keychain.delete().await.unwrap();
    assert!(keychain.load().await.unwrap().is_none());
    assert!(other.load().await.unwrap().is_some());
    other.delete().await.unwrap();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn whole_login_loopback_writes_provider_and_logs_out() {
    let server = Arc::new(Server::start().await);
    let tmp = tempfile::tempdir().unwrap();
    let ui = browser_ui(server.clone(), false);
    let result = session::login_inner(
        &server.client(),
        request(&server, &tmp),
        &ui,
        &CancellationToken::new(),
        Some((CredentialStoreKind::File, Flow::Loopback)),
    )
    .await
    .unwrap();
    assert_eq!(result.flow, Flow::Loopback);
    assert_eq!(server.count("/api/auth/oauth2/token"), 1);
    assert_eq!(server.count("/api/auth/device/code"), 0);
    let login = server.login_ref(&tmp.path().join("data"));
    assert_no_secret(tmp.path(), &store::credential_path(&login).unwrap());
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
    assert!(outcome.revoked && outcome.provider_removed);
}
#[tokio::test]
async fn device_request_denied_rate_limited_and_error_redaction() {
    for (status, code) in [
        (400, "unauthorized_client"),
        (429, "slow_down"),
        (400, "NEVER-SHOW"),
    ] {
        let server = Server::start().await;
        server.device_error(status, code);
        let discovered = instance(&server).await;
        let error = flow::authorize(
            &server.client(),
            &discovered,
            Flow::Device,
            "machine",
            &Ui::new(),
            &CancellationToken::new(),
        )
        .await
        .err()
        .unwrap();
        assert!(!error.to_string().contains("NEVER-SHOW"));
        if code == "unauthorized_client" {
            assert!(error.to_string().contains("admin turned device login off"));
        }
        if status == 429 {
            assert!(error.to_string().contains("2 seconds"));
        }
        assert_eq!(server.count("/api/auth/oauth2/token"), 0);
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn logout_revoke_failure_still_deletes_and_notifies() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let ui = Ui::new().keep_provider();
    run_login(&server, &tmp, &ui).await.unwrap();
    server.revoke_failure();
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
    assert!(!outcome.revoked);
    assert!(!tmp.path().join("data/credentials/wsmp.json").exists());
    assert!(
        ui.notices().iter().any(
            |notice| matches!(notice, Notice::Status(message) if message.contains("dashboard"))
        )
    );
    assert!(!format!("{:?}", ui.notices()).contains("NEVER-SHOW"));
}
#[cfg(unix)]
#[tokio::test]
async fn existing_loose_file_and_directory_modes_are_tightened() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 600).await;
    let path = store::credential_path(&login).unwrap();
    let dir = path.parent().unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o666)).unwrap();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    assert!(
        store::backend(&login)
            .unwrap()
            .load()
            .await
            .unwrap()
            .is_some()
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        std::fs::metadata(dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
}
#[test]
fn secret_debug_and_display_are_redacted() {
    let secret = Secret::new("NEVER-SHOW");
    assert_eq!(format!("{secret:?} {secret}"), "[redacted] [redacted]");
}

/// Rewrite the provider file's model entries the way an older login wrote
/// them: the invented all-text capabilities and no server record at all.
fn make_legacy(provider_path: &std::path::Path) {
    let mut value: Value = serde_json::from_slice(&std::fs::read(provider_path).unwrap()).unwrap();
    for model in value["models"].as_object_mut().unwrap().values_mut() {
        model.as_object_mut().unwrap().insert(
            "capabilities".into(),
            json!({"input":["text"],"output":["text"],"tools":true}),
        );
        model.as_object_mut().unwrap().remove("reasoning");
    }
    std::fs::write(provider_path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn refresh_repairs_login_written_capabilities_without_a_new_login() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    run_login(&server, &tmp, &Ui::new()).await.unwrap();
    let provider_path = config.join("providers/wsmp.json");
    let id = "kapic/deepseek-v41-flash-uncensored";
    // Today's state for everybody already logged in: all-text capabilities,
    // no record of what the server last said.
    make_legacy(&provider_path);
    // Nobody has a record of what the server last said yet:
    std::fs::remove_file(data.join("wsmp-models/wsmp.json")).unwrap();
    let before: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
    assert_eq!(
        before["models"][id]["capabilities"]["input"],
        json!(["text"])
    );

    let token_requests = server.count("/api/auth/oauth2/token");
    refresh(&server.client(), &config, &server.login_ref(&data))
        .await
        .unwrap();

    let after: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
    assert_eq!(
        after["models"][id]["capabilities"],
        json!({"input":["text","image"],"output":["text"],"tools":true})
    );
    assert_eq!(
        after["models"][id]["reasoning"],
        json!({"efforts":["none","low","high","max"],"default":"high"})
    );
    // No new login ran: the token was never redeemed again.
    assert_eq!(server.count("/api/auth/oauth2/token"), token_requests);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn user_set_values_survive_refresh_and_a_new_login() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    let provider_path = config.join("providers/wsmp.json");
    let id = "kapic/deepseek-v41-flash-uncensored";
    run_login(&server, &tmp, &Ui::new()).await.unwrap();
    // The user edits the provider file by hand.
    let mut value: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
    value["models"][id]["contextWindow"] = 777000.into();
    value["models"][id]["capabilities"] =
        json!({"input":["text","audio"],"output":["text"],"tools":true});
    value["models"][id]["label"] = "mine".into();
    value["models"]["hand/added"] = json!({"capabilities":{"input":["text"],"output":["text"],"tools":true},"contextWindow":4096});
    std::fs::write(&provider_path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();

    refresh(&server.client(), &config, &server.login_ref(&data))
        .await
        .unwrap();
    let after: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
    assert_eq!(after["models"][id]["contextWindow"], 777000);
    assert_eq!(
        after["models"][id]["capabilities"]["input"],
        json!(["text", "audio"])
    );
    assert_eq!(after["models"][id]["label"], "mine");
    assert!(after["models"].get("hand/added").is_some());

    run_login(&server, &tmp, &Ui::new()).await.unwrap();
    let after: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
    assert_eq!(after["models"][id]["contextWindow"], 777000);
    assert_eq!(
        after["models"][id]["capabilities"]["input"],
        json!(["text", "audio"])
    );
    assert_eq!(after["models"][id]["label"], "mine");
    assert!(after["models"].get("hand/added").is_some());
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn a_login_replaces_another_kind_of_provider_whole() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let provider_path = tmp.path().join("config/providers/wsmp.json");
    std::fs::create_dir_all(provider_path.parent().unwrap()).unwrap();
    // Set up by hand before: its own header does not go with a login.
    std::fs::write(
        &provider_path,
        br#"{"type":"openai-chat","baseUrl":"https://old.invalid/v1","headers":{"Authorization":"$OLD"},"models":{"old":{}}}"#,
    )
    .unwrap();
    let mut req = request(&server, &tmp);
    req.provider_id = Some("wsmp".into());
    session::login_inner(
        &server.client(),
        req,
        &Ui::new(),
        &CancellationToken::new(),
        Some((CredentialStoreKind::File, Flow::Device)),
    )
    .await
    .unwrap();
    let after: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
    assert!(after.get("headers").is_none());
    assert!(after["models"].get("old").is_none());
    assert_eq!(after["auth"]["type"], "wsmp");
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn refresh_takes_server_changed_values_and_new_models() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    let provider_path = config.join("providers/wsmp.json");
    let id = "kapic/deepseek-v41-flash-uncensored";
    run_login(&server, &tmp, &Ui::new()).await.unwrap();
    let first: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
    assert_eq!(first["models"][id]["contextWindow"], 131072);

    // The server changes the context size and adds a model.
    let mut changed = server.models_value();
    changed["data"][0]["context_window"] = 262144.into();
    changed["data"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"brand/new","context_length":4096}));
    server.set_models(changed);

    let token_requests = server.count("/api/auth/oauth2/token");
    refresh(&server.client(), &config, &server.login_ref(&data))
        .await
        .unwrap();

    let after: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
    assert_eq!(after["models"][id]["contextWindow"], 262144);
    assert_eq!(after["models"]["brand/new"]["contextWindow"], 4096);
    assert_eq!(server.count("/api/auth/oauth2/token"), token_requests);

    // The server drops the new model again: it goes here too.
    let mut dropped = server.models_value();
    dropped["data"].as_array_mut().unwrap().pop();
    server.set_models(dropped);
    refresh(&server.client(), &config, &server.login_ref(&data))
        .await
        .unwrap();
    let after: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
    assert!(after["models"].get("brand/new").is_none());
    assert!(after["models"].get(id).is_some());

    // A model the user limited to text is left out for a while and returns:
    // the limit is still theirs.
    let full = server.models_value();
    let text_only = json!({"input":["text"],"output":["text"],"tools":true});
    let mut limited = after;
    limited["models"][id]["capabilities"] = text_only.clone();
    std::fs::write(&provider_path, serde_json::to_vec_pretty(&limited).unwrap()).unwrap();
    for list in [json!({"data":[{"id":"another"}]}), full] {
        server.set_models(list);
        refresh(&server.client(), &config, &server.login_ref(&data))
            .await
            .unwrap();
    }
    let after: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
    assert_eq!(after["models"][id]["capabilities"], text_only);
    assert!(after["models"].get("another").is_none());
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn refresh_offline_returns_ok_and_leaves_the_provider_file_alone() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    let provider_path = config.join("providers/wsmp.json");
    run_login(&server, &tmp, &Ui::new()).await.unwrap();
    let before = std::fs::read(&provider_path).unwrap();
    // An unreachable origin: port 1 on the loopback refuses immediately.
    let offline = LoginRef::new(
        "wsmp",
        &data,
        ProviderAuth {
            kind: AuthKind::Wsmp,
            origin: "http://127.0.0.1:1".into(),
            store: CredentialStoreKind::File,
        },
    );
    assert!(refresh(&server.client(), &config, &offline).await.is_ok());
    assert_eq!(std::fs::read(&provider_path).unwrap(), before);
    // A server error is equally silent.
    server.models_fail();
    assert!(
        refresh(&server.client(), &config, &server.login_ref(&data))
            .await
            .is_ok()
    );
    assert_eq!(std::fs::read(&provider_path).unwrap(), before);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn byte_identical_refresh_establishes_the_record_so_hand_edits_survive() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    let provider_path = config.join("providers/wsmp.json");
    let record_path = data.join("wsmp-models/wsmp.json");
    let id = "kapic/deepseek-v41-flash-uncensored";
    run_login(&server, &tmp, &Ui::new()).await.unwrap();
    // Steady-state legacy state: the provider file already holds the
    // server's values, but the record is gone (config kept, data directory
    // reset).
    assert!(record_path.exists());
    std::fs::remove_file(&record_path).unwrap();
    let before = std::fs::read(&provider_path).unwrap();

    // A refresh whose merged result is byte-identical to the file must still
    // establish the record, without rewriting the file.
    refresh(&server.client(), &config, &server.login_ref(&data))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&provider_path).unwrap(), before);
    let record: Value = serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
    assert_eq!(record[id]["contextWindow"], 131072);
    assert_eq!(
        record[id]["capabilities"],
        json!({"input":["text","image"],"output":["text"],"tools":true})
    );

    // Hand-set after the establishing refresh, the value is the user's and
    // survives the next refresh.
    let mut object: Value = serde_json::from_slice(&before).unwrap();
    object["models"][id]["contextWindow"] = 777000.into();
    std::fs::write(&provider_path, serde_json::to_vec_pretty(&object).unwrap()).unwrap();

    refresh(&server.client(), &config, &server.login_ref(&data))
        .await
        .unwrap();
    let after: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
    assert_eq!(after["models"][id]["contextWindow"], 777000);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn empty_server_models_leave_the_record_and_file_alone() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    let provider_path = config.join("providers/wsmp.json");
    let record_path = data.join("wsmp-models/wsmp.json");
    let id = "kapic/deepseek-v41-flash-uncensored";
    run_login(&server, &tmp, &Ui::new()).await.unwrap();
    let before = std::fs::read(&provider_path).unwrap();
    let record_before = std::fs::read(&record_path).unwrap();
    let full = server.models_value();
    // A degraded answer with no models at all must not demote the record to
    // `{}`: the next real refresh then knows which values are the server's.
    server.set_models(json!({"data":[]}));
    refresh(&server.client(), &config, &server.login_ref(&data))
        .await
        .unwrap();
    assert_eq!(std::fs::read(&provider_path).unwrap(), before);
    assert_eq!(std::fs::read(&record_path).unwrap(), record_before);
    // And the preserved record still protects a later hand edit.
    let mut object: Value = serde_json::from_slice(&before).unwrap();
    object["models"][id]["contextWindow"] = 777000.into();
    std::fs::write(&provider_path, serde_json::to_vec_pretty(&object).unwrap()).unwrap();
    server.set_models(full);
    refresh(&server.client(), &config, &server.login_ref(&data))
        .await
        .unwrap();
    let after: Value = serde_json::from_slice(&std::fs::read(&provider_path).unwrap()).unwrap();
    assert_eq!(after["models"][id]["contextWindow"], 777000);
}
