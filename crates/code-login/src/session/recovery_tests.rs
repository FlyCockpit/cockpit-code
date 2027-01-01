use super::*;
use crate::security_tests::support::{Server, Ui};
use crate::{Flow, store::CredentialStore};
use code_config::CredentialStoreKind;
use serde_json::json;
use std::sync::{Arc, Mutex};

async fn instance(server: &Server) -> crate::Instance {
    discover(&server.client(), &parse_instance(&server.origin()).unwrap())
        .await
        .unwrap()
}
async fn login_at(
    server: &Server,
    config: &std::path::Path,
    data: &std::path::Path,
    ui: &dyn LoginUi,
) -> Result<LoginOutcome, LoginError> {
    login_inner(
        &server.client(),
        LoginRequest {
            instance: server.origin(),
            force_device: true,
            provider_id: Some("wsmp".into()),
            config_dir: config.into(),
            data_dir: data.into(),
            machine_name: Some("test".into()),
        },
        ui,
        &CancellationToken::new(),
        Some((CredentialStoreKind::File, Flow::Device)),
    )
    .await
}

struct ReplaceDuringQuestion<'a> {
    server: &'a Server,
    config: std::path::PathBuf,
    data: std::path::PathBuf,
    rewrite: bool,
    notices: Mutex<Vec<Notice>>,
}
#[async_trait::async_trait]
impl LoginUi for ReplaceDuringQuestion<'_> {
    async fn ask(&self, question: Question) -> bool {
        assert!(matches!(question, Question::RemoveProvider { .. }));
        if self.rewrite {
            login_at(self.server, &self.config, &self.data, &Ui::new())
                .await
                .unwrap();
        } else {
            // In-place edits can preserve file identity; credential generation
            // alone must retain a provider reusing byte-identical JSON.
            let _config = provider::lock(&self.config, "wsmp").await.unwrap();
            let reference = self.server.login_ref(&self.data);
            let _credential = store::lock(&reference).await.unwrap();
            let discovered = instance(self.server).await;
            let tokens = serde_json::from_value(json!({"access_token":"replacement-access","refresh_token":"replacement-refresh","token_type":"Bearer","expires_in":600})).unwrap();
            store::backend(&reference)
                .unwrap()
                .save(&Credential::new(&discovered, tokens).unwrap())
                .await
                .unwrap();
        }
        true
    }
    fn notice(&self, notice: Notice) {
        self.notices.lock().unwrap().push(notice);
    }
    fn open_browser(&self, _: &str) -> bool {
        false
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn logout_retains_identical_json_relogin_same_or_different_data_dirs() {
    for different_data in [false, true] {
        let server = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let data = tmp.path().join("data");
        login_at(&server, &config, &data, &Ui::new()).await.unwrap();
        let original = std::fs::read(config.join("providers/wsmp.json")).unwrap();
        let ui = ReplaceDuringQuestion {
            server: &server,
            config: config.clone(),
            data: if different_data {
                tmp.path().join("other-data")
            } else {
                data.clone()
            },
            rewrite: true,
            notices: Mutex::new(Vec::new()),
        };
        let result = logout_with_stores(
            &server.client(),
            LogoutRequest {
                provider_id: None,
                config_dir: config.clone(),
                data_dir: data,
            },
            &ui,
            |reference, _| Ok(vec![store::backend(reference)?]),
        )
        .await
        .unwrap();
        assert!(!result.provider_removed);
        assert_eq!(
            std::fs::read(config.join("providers/wsmp.json")).unwrap(),
            original
        );
        assert!(ui.notices.lock().unwrap().iter().any(|notice| matches!(notice, Notice::Status(message) if message == "providers/wsmp.json changed since logout started; kept it")));
        assert!(
            store::backend(&server.login_ref(&ui.data))
                .unwrap()
                .load()
                .await
                .unwrap()
                .is_some()
        );
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn logout_generation_change_keeps_in_place_identical_provider() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    login_at(&server, &config, &data, &Ui::new()).await.unwrap();
    let ui = ReplaceDuringQuestion {
        server: &server,
        config: config.clone(),
        data: data.clone(),
        rewrite: false,
        notices: Mutex::new(Vec::new()),
    };
    let result = logout_with_stores(
        &server.client(),
        LogoutRequest {
            provider_id: None,
            config_dir: config,
            data_dir: data,
        },
        &ui,
        |reference, _| Ok(vec![store::backend(reference)?]),
    )
    .await
    .unwrap();
    assert!(!result.provider_removed);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn config_lock_serializes_shared_config_across_different_data_dirs() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data1 = tmp.path().join("one");
    let data2 = tmp.path().join("two");
    login_at(&server, &config, &data1, &Ui::new())
        .await
        .unwrap();
    let guard = provider::lock(&config, "wsmp").await.unwrap();
    let mut waiter = provider::LockWaiter::observe(&config, "wsmp");
    let second_ui = Ui::new();
    let second = login_at(&server, &config, &data2, &second_ui);
    tokio::pin!(second);
    tokio::select! {
        _ = waiter.blocked() => {},
        _ = &mut second => panic!("login finished while its config lock was held"),
    }

    assert!(!data2.join("credentials/wsmp.json").exists());
    drop(guard);
    assert!(second.await.is_ok());
    assert!(data2.join("credentials/wsmp.json").exists());
}

struct RefuseRestore {
    inner: Box<dyn CredentialStore>,
    partial: bool,
    deletes: Arc<std::sync::atomic::AtomicUsize>,
}
#[async_trait::async_trait]
impl CredentialStore for RefuseRestore {
    async fn load(&self) -> Result<Option<Credential>, LoginError> {
        self.inner.load().await
    }
    async fn save(&self, credential: &Credential) -> Result<(), LoginError> {
        if self.partial {
            self.inner.save(credential).await?;
        }
        Err(LoginError::Store("injected restore failure".into()))
    }
    async fn delete(&self) -> Result<(), LoginError> {
        self.deletes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.inner.delete().await
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn failed_restore_repairs_working_new_grant_or_revokes_unreferenced_new_grant() {
    for (names_new, partial) in [(true, false), (false, false), (true, true)] {
        let old = Server::start().await;
        let new = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let data = tmp.path().join("data");
        login_at(&old, &config, &data, &Ui::new()).await.unwrap();
        let old_ref = old.login_ref(&data);
        let new_ref = new.login_ref(&data);
        let backend = store::backend(&new_ref).unwrap();
        let old_credential = backend.load().await.unwrap().unwrap();
        let mut old_value = serde_json::to_value(&old_credential).unwrap();
        old_value["accessToken"] = "distinct-old-access".into();
        old_value["refreshToken"] = "distinct-old-refresh".into();
        let old_credential: Credential = serde_json::from_value(old_value).unwrap();
        backend.save(&old_credential).await.unwrap();
        let discovered = instance(&new).await;
        let mut pending = flow::authorize(
            &new.client(),
            &discovered,
            Flow::Device,
            "test",
            &Ui::new(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        let deletes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let previous = (
            old_credential,
            Box::new(RefuseRestore {
                inner: store::backend(&old_ref).unwrap(),
                partial,
                deletes: deletes.clone(),
            }) as Box<dyn CredentialStore>,
            false,
        );
        let result: Result<(), _> = install_transaction(
            backend.as_ref(),
            pending.credential(),
            Some(&previous),
            async {
                if names_new {
                    let expected = provider::revision(&config, "wsmp").await?;
                    provider::write(
                        &config,
                        &data,
                        "wsmp",
                        &discovered,
                        CredentialStoreKind::File,
                        Default::default(),
                        expected,
                    )
                    .await?;
                }
                Err(LoginError::Config("injected publication failure".into()))
            },
        )
        .await;
        assert!(matches!(result, Err((_, true))));
        let (kept, cleanup_failed) =
            recover_failed_install(&config, &new_ref, backend.as_ref(), &mut pending).await;
        assert_eq!(kept, names_new);
        assert!(!cleanup_failed);
        assert!(pending.revoke().await);
        assert_eq!(new.saw_revocation("refresh-secret-0"), !kept);
        assert_eq!(backend.load().await.unwrap().is_some(), kept);
        if kept {
            assert!(
                backend
                    .load()
                    .await
                    .unwrap()
                    .unwrap()
                    .validate(&new_ref)
                    .is_ok()
            );
        }
        assert_eq!(deletes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn malformed_or_missing_provider_relogin_recovers_and_retires_old_origin() {
    for missing in [false, true] {
        let old = Server::start().await;
        let new = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let data = tmp.path().join("data");
        login_at(&old, &config, &data, &Ui::new()).await.unwrap();
        if missing {
            std::fs::remove_file(config.join("providers/wsmp.json")).unwrap();
        } else {
            std::fs::write(config.join("providers/wsmp.json"), b"malformed").unwrap();
        }
        login_at(&new, &config, &data, &Ui::new()).await.unwrap();
        assert!(old.saw_revocation("refresh-secret-0"));
        assert!(
            store::backend(&new.login_ref(&data))
                .unwrap()
                .load()
                .await
                .unwrap()
                .unwrap()
                .validate(&new.login_ref(&data))
                .is_ok()
        );
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn selected_storage_notice_precedes_device_authorization() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let ui = Ui::new();
    login_at(
        &server,
        &tmp.path().join("config"),
        &tmp.path().join("data"),
        &ui,
    )
    .await
    .unwrap();
    let notices = ui.notices();
    let storage = notices.iter().position(|notice| matches!(notice, Notice::Status(message) if message.contains("The token will be stored in") && message.contains("credentials/wsmp.json (0600)"))).unwrap();
    let device = notices
        .iter()
        .position(|notice| matches!(notice, Notice::DeviceCode { .. }))
        .unwrap();
    assert!(storage < device);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn malformed_or_missing_provider_logout_probes_only_available_keychain() {
    for missing in [false, true] {
        let server = Server::start().await;
        let tmp = tempfile::tempdir().unwrap();
        let config = tmp.path().join("config");
        let data = tmp.path().join("data");
        login_at(&server, &config, &data, &Ui::new()).await.unwrap();
        let path = config.join("providers/wsmp.json");
        if missing {
            std::fs::remove_file(&path).unwrap();
        } else {
            std::fs::write(path, b"malformed").unwrap();
        }
        let ui = Ui::new();
        let result = logout(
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
        assert!(result.revoked && result.credential_deleted);
        assert!(!ui.notices().iter().any(|notice| matches!(notice, Notice::Status(message) if message.contains("keychain item could not be removed"))));
    }
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn shared_config_replacement_accepts_one_stale_revision_and_revokes_loser() {
    let old = Server::start().await;
    let first = Server::start().await;
    let second = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let first_data = tmp.path().join("one");
    let second_data = tmp.path().join("two");
    login_at(&old, &config, &tmp.path().join("original"), &Ui::new())
        .await
        .unwrap();
    let guard = provider::lock(&config, "wsmp").await.unwrap();
    let mut waiter = provider::LockWaiter::observe(&config, "wsmp");
    let first_ui = Ui::new();
    let second_ui = Ui::new();
    let attempts = async {
        tokio::join!(
            login_at(&first, &config, &first_data, &first_ui),
            login_at(&second, &config, &second_data, &second_ui)
        )
    };
    tokio::pin!(attempts);
    tokio::select! {
        _ = async {
            waiter.blocked().await;
            waiter.blocked().await;
        } => {},
        _ = &mut attempts => panic!("replacement finished while its config lock was held"),
    }

    assert_eq!(first.count("/v1/models"), 1);
    assert_eq!(second.count("/v1/models"), 1);
    drop(guard);
    let (a, b) = attempts.await;
    assert_ne!(a.is_ok(), b.is_ok());
    assert_ne!(
        first_data.join("credentials/wsmp.json").exists(),
        second_data.join("credentials/wsmp.json").exists()
    );
    let (loser, error) = if let Err(error) = a {
        (&first, error)
    } else {
        (&second, b.unwrap_err())
    };
    assert!(error.to_string().contains("another login changed"));
    assert!(loser.saw_revocation("refresh-secret-0"));
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires Linux Secret Service")]
async fn secret_service_malformed_provider_relogin_retires_only_old_account_when_enabled() {
    if std::env::var("COCKPIT_CODE_TEST_SECRET_SERVICE").as_deref() != Ok("1") {
        return;
    }
    let old = Server::start().await;
    let new = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    for (index, server) in [&old, &new].into_iter().enumerate() {
        if index == 1 {
            std::fs::write(config.join("providers/wsmp.json"), b"malformed").unwrap();
        }
        login_inner(
            &server.client(),
            LoginRequest {
                instance: server.origin(),
                force_device: true,
                provider_id: Some("wsmp".into()),
                config_dir: config.clone(),
                data_dir: data.clone(),
                machine_name: Some("test".into()),
            },
            &Ui::new(),
            &CancellationToken::new(),
            Some((CredentialStoreKind::Keychain, Flow::Device)),
        )
        .await
        .unwrap();
    }
    let reference = |server: &Server| {
        LoginRef::new(
            "wsmp",
            &data,
            ProviderAuth {
                kind: AuthKind::Wsmp,
                origin: server.origin(),
                store: CredentialStoreKind::Keychain,
            },
        )
    };
    assert!(old.saw_revocation("refresh-secret-0"));
    assert!(!new.saw_revocation("refresh-secret-0"));
    assert!(
        store::backend(&reference(&old))
            .unwrap()
            .load()
            .await
            .unwrap()
            .is_none()
    );
    let backend = store::backend(&reference(&new)).unwrap();
    assert!(
        backend
            .load()
            .await
            .unwrap()
            .unwrap()
            .validate(&reference(&new))
            .is_ok()
    );
    backend.delete().await.unwrap();
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires Linux Secret Service")]
async fn secret_service_available_orphans_are_swept_for_file_provider_when_enabled() {
    if std::env::var("COCKPIT_CODE_TEST_SECRET_SERVICE").as_deref() != Ok("1") {
        return;
    }
    let old = Server::start().await;
    let current = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    login_at(&old, &config, &data, &Ui::new()).await.unwrap();
    let credential = store::backend(&old.login_ref(&data))
        .unwrap()
        .load()
        .await
        .unwrap()
        .unwrap();
    let keychain_ref = LoginRef::new(
        "wsmp",
        &data,
        ProviderAuth {
            kind: AuthKind::Wsmp,
            origin: old.origin(),
            store: CredentialStoreKind::Keychain,
        },
    );
    let keychain = store::backend(&keychain_ref).unwrap();
    keychain.save(&credential).await.unwrap();
    login_at(&current, &config, &data, &Ui::new())
        .await
        .unwrap();
    let result = logout(
        &current.client(),
        LogoutRequest {
            provider_id: None,
            config_dir: config,
            data_dir: data,
        },
        &Ui::new(),
    )
    .await
    .unwrap();
    assert!(result.revoked && result.credential_deleted && result.provider_removed);
    assert!(keychain.load().await.unwrap().is_none());
    assert!(old.saw_revocation("refresh-secret-0") && current.saw_revocation("refresh-secret-0"));
}

struct UnreadableRestore;
#[async_trait::async_trait]
impl CredentialStore for UnreadableRestore {
    async fn load(&self) -> Result<Option<Credential>, LoginError> {
        Err(LoginError::Store("injected unavailable store".into()))
    }
    async fn save(&self, _: &Credential) -> Result<(), LoginError> {
        Err(LoginError::Store("injected unavailable store".into()))
    }
    async fn delete(&self) -> Result<(), LoginError> {
        panic!("must keep the credential named by the provider")
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn failed_restore_with_unreadable_store_never_revokes_provider_referenced_grant() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    login_at(&server, &config, &data, &Ui::new()).await.unwrap();
    let discovered = instance(&server).await;
    let mut pending = flow::authorize(
        &server.client(),
        &discovered,
        Flow::Device,
        "test",
        &Ui::new(),
        &CancellationToken::new(),
    )
    .await
    .unwrap();
    let (kept, _) = recover_failed_install(
        &config,
        &server.login_ref(&data),
        &UnreadableRestore,
        &mut pending,
    )
    .await;
    assert!(kept);
    assert!(pending.revoke().await);
    assert!(!server.saw_revocation("refresh-secret-0"));
    assert!(
        store::backend(&server.login_ref(&data))
            .unwrap()
            .load()
            .await
            .unwrap()
            .is_some()
    );
}

#[cfg(unix)]
#[tokio::test]
async fn logout_with_unwritable_provider_lock_still_revokes_and_deletes() {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    login_at(&server, &config, &data, &Ui::new()).await.unwrap();
    // An unusable lock models a read-only providers directory even as root.
    let lock = config.join("providers/.wsmp.lock");
    std::fs::remove_file(&lock).unwrap();
    std::os::unix::fs::symlink("missing", lock).unwrap();
    let ui = Ui::new();
    let outcome = logout(
        &server.client(),
        LogoutRequest {
            provider_id: None,
            config_dir: config.clone(),
            data_dir: data.clone(),
        },
        &ui,
    )
    .await
    .unwrap();
    assert!(outcome.revoked && outcome.credential_deleted);
    assert!(!outcome.provider_removed);
    assert!(config.join("providers/wsmp.json").is_file());
    assert!(!data.join("credentials/wsmp.json").exists());
    assert!(
        !ui.questions()
            .iter()
            .any(|q| matches!(q, Question::RemoveProvider { .. }))
    );
    assert!(ui.notices().iter().any(|n| matches!(n, Notice::Status(s) if s == "could not create the provider lock (read-only or inaccessible providers/); remove providers/wsmp.json yourself if you want")));
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn logout_keeps_in_place_provider_edit_with_precise_notice() {
    struct EditedProvider {
        path: std::path::PathBuf,
        notices: Mutex<Vec<Notice>>,
    }
    #[async_trait::async_trait]
    impl LoginUi for EditedProvider {
        async fn ask(&self, question: Question) -> bool {
            use std::io::Write;
            assert!(matches!(question, Question::RemoveProvider { .. }));
            std::fs::OpenOptions::new()
                .append(true)
                .open(&self.path)
                .unwrap()
                .write_all(b"\n")
                .unwrap();
            true
        }
        fn notice(&self, notice: Notice) {
            self.notices.lock().unwrap().push(notice);
        }
        fn open_browser(&self, _: &str) -> bool {
            false
        }
    }
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let config = tmp.path().join("config");
    let data = tmp.path().join("data");
    login_at(&server, &config, &data, &Ui::new()).await.unwrap();
    let ui = EditedProvider {
        path: config.join("providers/wsmp.json"),
        notices: Mutex::default(),
    };
    let result = logout(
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
    assert!(result.revoked && result.credential_deleted);
    assert!(!result.provider_removed);
    assert!(ui.path.exists());
    assert!(ui.notices.lock().unwrap().iter().any(|notice| matches!(notice, Notice::Status(message) if message == "providers/wsmp.json changed since logout started; kept it")));
}
