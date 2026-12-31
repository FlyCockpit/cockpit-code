use super::*;
use std::time::Duration;

async fn replacement(server: &Server, tmp: &tempfile::TempDir) -> Result<LoginOutcome, LoginError> {
    let mut req = request(server, tmp);
    req.provider_id = Some("wsmp".into());
    session::login_inner(
        &server.client(),
        req,
        &Ui::new(),
        &CancellationToken::new(),
        Some((CredentialStoreKind::File, Flow::Device)),
    )
    .await
}

async fn wait_revoked(server: &Server) {
    server.wait_for("/api/auth/oauth2/revoke", 1).await;
    assert!(server.saw_revocation("refresh-secret-0"));
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn replacement_model_failure_preserves_old_login() {
    let old = Server::start().await;
    let new = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    run_login(&old, &tmp, &Ui::new()).await.unwrap();
    let login = old.login_ref(&tmp.path().join("data"));
    let before = std::fs::read(store::credential_path(&login).unwrap()).unwrap();
    new.models_fail();
    assert!(replacement(&new, &tmp).await.is_err());
    wait_revoked(&new).await;
    assert!(std::fs::read(store::credential_path(&login).unwrap()).unwrap() == before);
    assert_eq!(old.count("/api/auth/oauth2/revoke"), 0);
    assert!(access_token(&old.client(), &login, None).await.is_ok());
}

#[cfg(unix)]
#[tokio::test]
async fn replacement_provider_write_failure_restores_old_login() {
    let old = Server::start().await;
    let new = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    run_login(&old, &tmp, &Ui::new()).await.unwrap();
    let login = old.login_ref(&tmp.path().join("data"));
    let before = std::fs::read(store::credential_path(&login).unwrap()).unwrap();
    let path = tmp.path().join("config/providers/wsmp.json");
    let original = tmp.path().join("original.json");
    std::fs::rename(&path, &original).unwrap();
    std::os::unix::fs::symlink(&original, &path).unwrap();
    let error = replacement(&new, &tmp).await.unwrap_err();
    assert!(error.to_string().contains("cannot write provider"));
    wait_revoked(&new).await;
    assert!(std::fs::read(store::credential_path(&login).unwrap()).unwrap() == before);
    assert_eq!(old.count("/api/auth/oauth2/revoke"), 0);
    assert!(access_token(&old.client(), &login, None).await.is_ok());
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn dropped_model_listing_revokes_new_and_preserves_old_login() {
    for drop_future in [false, true] {
        let old = Server::start().await;
        let new = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        run_login(&old, &tmp, &Ui::new()).await.unwrap();
        let login = old.login_ref(&tmp.path().join("data"));
        let before = std::fs::read(store::credential_path(&login).unwrap()).unwrap();
        let mut listing = new.hold("/v1/models");
        let mut req = request(&new, &tmp);
        req.provider_id = Some("wsmp".into());
        let client = new.client();
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let task = tokio::spawn(async move {
            session::login_inner(
                &client,
                req,
                &Ui::new(),
                &task_cancel,
                Some((CredentialStoreKind::File, Flow::Device)),
            )
            .await
        });
        // Unanswered until the new grant is revoked: neither end waits for it.
        let answer = listing.arrival().await;
        if drop_future {
            task.abort();
        } else {
            cancel.cancel();
        }
        let _ = task.await;
        wait_revoked(&new).await;
        answer.release();
        assert!(std::fs::read(store::credential_path(&login).unwrap()).unwrap() == before);
        assert_eq!(old.count("/api/auth/oauth2/revoke"), 0);
        assert!(access_token(&old.client(), &login, None).await.is_ok());
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn provider_created_or_changed_after_choice_aborts_install() {
    for existed in [false, true] {
        let server = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let mut listing = server.hold("/v1/models");
        let path = tmp.path().join("config/providers/wsmp.json");
        if existed {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, b"{}").unwrap();
        }
        let mut req = request(&server, &tmp);
        req.provider_id = Some("wsmp".into());
        let client = server.client();
        let task = tokio::spawn(async move {
            session::login_inner(
                &client,
                req,
                &Ui::new(),
                &CancellationToken::new(),
                Some((CredentialStoreKind::File, Flow::Device)),
            )
            .await
        });
        let answer = listing.arrival().await;
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"another login's provider").unwrap();
        answer.release();
        let error = task.await.unwrap().unwrap_err();
        assert_eq!(
            error.to_string(),
            "another login changed providers/wsmp.json; run the login again"
        );
        assert_eq!(std::fs::read(path).unwrap(), b"another login's provider");
        wait_revoked(&server).await;
        assert!(!tmp.path().join("data/credentials/wsmp.json").exists());
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn dropped_install_completes_replaced_grant_revocation() {
    let old = Server::start().await;
    let new = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    run_login(&old, &tmp, &Ui::new()).await.unwrap();
    let mut revocations = old.hold("/api/auth/oauth2/revoke");
    let mut req = request(&new, &tmp);
    req.provider_id = Some("wsmp".into());
    let client = new.client();
    let task = tokio::spawn(async move {
        session::login_inner(
            &client,
            req,
            &Ui::new(),
            &CancellationToken::new(),
            Some((CredentialStoreKind::File, Flow::Device)),
        )
        .await
    });
    let answer = revocations.arrival().await;
    task.abort();
    let _ = task.await;
    answer.release();
    // Waiting for the provider lock proves the detached transaction finished.
    let login = new.login_ref(&tmp.path().join("data"));
    let _guard = store::lock(&login).await.unwrap();
    drop(_guard);
    assert!(access_token(&new.client(), &login, None).await.is_ok());
    assert_eq!(new.count("/api/auth/oauth2/revoke"), 0);
    assert!(old.saw_revocation("refresh-secret-0"));
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn dropped_refresh_saves_rotated_token() {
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
    answer.release();
    let _guard = store::lock(&login).await.unwrap();
    let value: Value =
        serde_json::from_slice(&std::fs::read(store::credential_path(&login).unwrap()).unwrap())
            .unwrap();
    assert!(value["refreshToken"] == "refresh-secret-1");
    assert_eq!(server.refresh_count(), 1);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn external_delete_and_relogin_invalidate_cached_token() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 30).await;
    let first = access_token(&server.client(), &login, None).await.unwrap();
    let other = server.login_ref(tmp.path());
    {
        let _guard = store::lock(&other).await.unwrap();
        store::backend(&other).unwrap().delete().await.unwrap();
    }
    assert!(matches!(
        access_token(&server.client(), &login, None).await,
        Err(TokenError::LoggedOut { .. })
    ));
    assert_eq!(server.refresh_count(), 1);
    seed(&server, tmp.path(), 600).await;
    let next = access_token(&server.client(), &login, None).await.unwrap();
    assert!(next != first && next == Secret::new("access-secret-0"));
    assert_eq!(server.refresh_count(), 1);
    // A second process installs a different grant while this cache is primed.
    let backend = store::backend(&other).unwrap();
    let mut credential = backend.load().await.unwrap().unwrap();
    credential.rotate(serde_json::from_value(json!({"access_token":"access-secret-new-login", "refresh_token":"refresh-secret-new-login", "expires_in":600, "token_type":"Bearer", "scope":"models:invoke offline_access"})).unwrap()).unwrap();
    {
        let _guard = store::lock(&other).await.unwrap();
        backend.save(&credential).await.unwrap();
    }
    let relogged = access_token(&server.client(), &login, None).await.unwrap();
    assert!(relogged == Secret::new("access-secret-new-login") && relogged != next);
    assert_eq!(server.refresh_count(), 1);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn reject_deletes_only_matching_current_token() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = seed(&server, tmp.path(), 30).await;
    let newer = access_token(&server.client(), &login, None).await.unwrap();
    assert!(matches!(
        reject(&server.client(), &login, &Secret::new("access-secret-0")).await,
        Err(TokenError::Store(_))
    ));
    assert!(access_token(&server.client(), &login, None).await.unwrap() == newer);
    reject(&server.client(), &login, &newer).await.unwrap();
    assert!(matches!(
        access_token(&server.client(), &login, None).await,
        Err(TokenError::LoggedOut { .. })
    ));
    assert_eq!(server.refresh_count(), 1);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn corrupt_mismatched_and_orphaned_logout_removes_credentials() {
    for case in ["corrupt", "mismatched", "missing-provider"] {
        let server = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        run_login(&server, &tmp, &Ui::new()).await.unwrap();
        let login = server.login_ref(&tmp.path().join("data"));
        let path = store::credential_path(&login).unwrap();
        let provider = tmp.path().join("config/providers/wsmp.json");
        match case {
            "corrupt" => std::fs::write(&path, b"not json").unwrap(),
            "mismatched" => {
                let mut value: Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                value["origin"] = "https://other.invalid".into();
                std::fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
            }
            _ => std::fs::remove_file(provider).unwrap(),
        }
        let ui = Ui::new().keep_provider();
        let result = logout(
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
        assert!(!path.exists());
        assert_eq!(
            server.count("/api/auth/oauth2/revoke"),
            usize::from(case == "missing-provider")
        );
        if case != "missing-provider" {
            assert!(!result.revoked);
        }
        if case != "missing-provider" || !result.credential_deleted {
            assert!(
                ui.notices()
                    .iter()
                    .any(|n| matches!(n, Notice::Status(s) if s.contains("dashboard")))
            );
        }
        if case == "missing-provider" {
            assert!(tmp.path().join("data/credentials/wsmp.gen").exists());
        }
    }
}

#[tokio::test]
async fn device_polling_survives_network_and_server_errors() {
    let server = Server::start().await;
    server.polls(&["network_error", "server_error"]);
    let discovered = instance(&server).await;
    flow::authorize(
        &server.client(),
        &discovered,
        Flow::Device,
        "machine",
        &Ui::new(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(server.count("/api/auth/oauth2/token"), 3);
}

#[tokio::test]
async fn endpoint_normalization_and_device_display_sanitization() {
    let server = Server::start().await;
    let mut marker = server.marker();
    marker["modelApiBaseUrl"] = format!("{}/a/../v1", server.origin()).into();
    server.set_marker(marker.clone());
    let discovered = instance(&server).await;
    assert_eq!(discovered.model_api(), format!("{}/v1", server.origin()));
    let config = tempfile::tempdir().unwrap();
    provider::write(
        config.path(),
        config.path(),
        "wsmp",
        &discovered,
        CredentialStoreKind::File,
        std::collections::BTreeMap::new(),
        None,
    )
    .await
    .unwrap();
    let written: Value =
        serde_json::from_slice(&std::fs::read(config.path().join("providers/wsmp.json")).unwrap())
            .unwrap();
    assert_eq!(written["baseUrl"], format!("{}/v1", server.origin()));
    server.set_device(json!({"device_code":"device-secret","user_code":"wdjbmjht","verification_uri":format!("{}/a/../device", server.origin()),"expires_in":600,"interval":1}));
    let ui = Ui::new();
    flow::authorize(
        &server.client(),
        &discovered,
        Flow::Device,
        "machine",
        &ui,
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(
        matches!(&ui.notices()[0], Notice::DeviceCode { verification_uri, user_code, .. } if verification_uri == &format!("{}/device", server.origin()) && user_code == "WDJB-MJHT")
    );
    for suffix in ["/v1\n", "/v1 ", "/v\t1"] {
        marker["modelApiBaseUrl"] = format!("{}{suffix}", server.origin()).into();
        server.set_marker(marker.clone());
        assert!(
            discover(&server.client(), &parse_instance(&server.origin()).unwrap())
                .await
                .is_err()
        );
    }
    assert!(!contract::DEVICE_DISABLED.contains("without --device"));
}

struct CancelQuestion {
    cancel: CancellationToken,
    replace: bool,
}
#[async_trait::async_trait]
impl LoginUi for CancelQuestion {
    async fn ask(&self, question: Question) -> bool {
        if matches!(question, Question::ReplaceProvider { .. }) || !self.replace {
            self.cancel.cancel();
            std::future::pending().await
        } else {
            true
        }
    }
    fn notice(&self, _: Notice) {}
    fn open_browser(&self, _: &str) -> bool {
        false
    }
}
#[tokio::test]
async fn cancellation_ends_origin_and_replacement_questions() {
    for replace in [false, true] {
        let server = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        if replace {
            #[cfg(not(windows))]
            run_login(&server, &tmp, &Ui::new()).await.unwrap();
            #[cfg(windows)]
            {
                let path = tmp.path().join("config/providers/wsmp.json");
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(
                    path,
                    serde_json::to_vec(&json!({
                        "auth": {"type": "wsmp", "origin": server.origin(), "store": "file"}
                    }))
                    .unwrap(),
                )
                .unwrap();
            }
        }
        let device_requests = usize::from(replace && !cfg!(windows));
        let cancel = CancellationToken::new();
        let ui = CancelQuestion {
            cancel: cancel.clone(),
            replace,
        };
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            session::login_inner(
                &server.client(),
                request(&server, &tmp),
                &ui,
                &cancel,
                Some((CredentialStoreKind::File, Flow::Device)),
            ),
        )
        .await
        .unwrap();
        assert!(matches!(result, Err(LoginError::Cancelled)));
        assert_eq!(server.count("/api/auth/device/code"), device_requests);
    }
}
