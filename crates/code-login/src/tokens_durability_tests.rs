use super::*;
use crate::security_tests::support::Server;
use crate::{LoginError, contract::TokenResponse};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

async fn setup() -> (Server, tempfile::TempDir, LoginRef) {
    let server = Server::start().await;
    let tmp = tempfile::tempdir().unwrap();
    let login = server.login_ref(tmp.path());
    let instance = crate::discover(
        &server.client(),
        &crate::parse_instance(&server.origin()).unwrap(),
    )
    .await
    .unwrap();
    let tokens: TokenResponse = serde_json::from_value(serde_json::json!({"access_token":"access-secret-0", "refresh_token":"refresh-secret-0", "token_type":"Bearer", "expires_in":30, "scope":"models:invoke offline_access"})).unwrap();
    store::backend(&login)
        .unwrap()
        .save(&store::Credential::new(&instance, tokens).unwrap())
        .await
        .unwrap();
    (server, tmp, login)
}
struct PublishedFailure {
    inner: Box<dyn CredentialStore>,
    calls: AtomicUsize,
}
#[async_trait::async_trait]
impl CredentialStore for PublishedFailure {
    async fn load(&self) -> Result<Option<store::Credential>, LoginError> {
        self.inner.load().await
    }
    async fn save(&self, credential: &store::Credential) -> Result<(), LoginError> {
        self.inner.save(credential).await?;
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            Err(LoginError::Store("injected directory sync failure".into()))
        } else {
            Ok(())
        }
    }
    async fn delete(&self) -> Result<(), LoginError> {
        self.inner.delete().await
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn published_rotation_requires_successful_durable_retry_before_use() {
    let (server, _tmp, login) = setup().await;
    let backend = PublishedFailure {
        inner: store::backend(&login).unwrap(),
        calls: AtomicUsize::new(0),
    };
    let _guard = store::lock(&login).await.unwrap();
    assert!(matches!(
        refresh_locked(&server.client(), &login, None, &backend).await,
        Err(TokenError::Store(_))
    ));
    assert!(pending_for(&login).is_some());
    assert!(cached(&login, None, &store::generation(&login).await).is_none());
    let (token, _) = refresh_locked(&server.client(), &login, None, &backend)
        .await
        .unwrap();
    assert!(backend.load().await.unwrap().unwrap().rejects(&token));
    assert_eq!(backend.calls.load(Ordering::SeqCst), 2);
    assert_eq!(server.refresh_count(), 1);
    assert_eq!(server.count("/api/auth/oauth2/revoke"), 0);
}
struct CleanupFailure {
    inner: Box<dyn CredentialStore>,
    load_fails: AtomicBool,
    generation: std::path::PathBuf,
}
#[async_trait::async_trait]
impl CredentialStore for CleanupFailure {
    async fn load(&self) -> Result<Option<store::Credential>, LoginError> {
        if self.load_fails.swap(false, Ordering::SeqCst) {
            Err(LoginError::Store("unlock store before logout".into()))
        } else {
            self.inner.load().await
        }
    }
    async fn save(&self, credential: &store::Credential) -> Result<(), LoginError> {
        self.inner.save(credential).await
    }
    async fn delete(&self) -> Result<(), LoginError> {
        // Match the production stores' invalidation-before-removal contract.
        crate::persistence::atomic_write(&self.generation, &[42; 32])?;
        Err(LoginError::Store("unlock store before logout".into()))
    }
}
#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn rejected_token_is_tombstoned_despite_load_or_delete_failure_and_new_login_works() {
    for load_fails in [false, true] {
        let (server, _tmp, login) = setup().await;
        // Prime the cache while the original token is still usable.
        let old = access_token(&server.client(), &login, None).await.unwrap();
        let backend = CleanupFailure {
            inner: store::backend(&login).unwrap(),
            load_fails: AtomicBool::new(load_fails),
            generation: store::credential_path(&login)
                .unwrap()
                .with_extension("gen"),
        };
        let guard = store::lock(&login).await.unwrap();
        let error = reject_locked(&server.client(), &login, &old, &backend)
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "unlock store before logout");
        assert!(matches!(
            refresh_locked(&server.client(), &login, None, &backend).await,
            Err(TokenError::LoggedOut { .. })
        ));
        let mut replacement = backend.load().await.unwrap().unwrap();
        let tokens = serde_json::from_value(serde_json::json!({"access_token":"replacement-access", "refresh_token":"replacement-refresh", "token_type":"Bearer", "expires_in":600, "scope":"models:invoke offline_access"})).unwrap();
        let (new, _) = replacement.rotate(tokens).unwrap();
        backend.save(&replacement).await.unwrap();
        drop(guard);
        let current = access_token(&server.client(), &login, None).await.unwrap();
        assert!(current == new);
        assert!(current != old);
    }
}
#[tokio::test(start_paused = true)]
async fn production_drain_budget_waits_beyond_ten_seconds() {
    let finished = Arc::new(AtomicBool::new(false));
    let shared = finished.clone();
    let _work = crate::owned::spawn(async move {
        tokio::time::sleep(Duration::from_secs(15)).await;
        shared.store(true, Ordering::SeqCst);
    });
    drain(Duration::from_secs(45)).await;
    assert!(
        finished.load(Ordering::SeqCst),
        "normal shutdown must finish registered work beyond the old ten-second deadline"
    );
    let pending = crate::owned::spawn(async {
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    let start = tokio::time::Instant::now();
    drain(Duration::from_secs(45)).await;
    assert_eq!(start.elapsed(), Duration::from_secs(45));
    assert!(!pending.is_finished());
    pending.abort();
    let _ = pending.await;
}

#[cfg(unix)]
#[tokio::test]
async fn rejection_is_retained_when_lock_acquisition_fails() {
    let (server, _tmp, login) = setup().await;
    let token = access_token(&server.client(), &login, None).await.unwrap();
    let lock_path = login.data_dir().join("credentials/wsmp.lock");
    std::fs::remove_file(&lock_path).unwrap();
    std::os::unix::fs::symlink("missing", &lock_path).unwrap();
    assert!(matches!(
        reject(&server.client(), &login, &token).await,
        Err(TokenError::Store(_))
    ));
    std::fs::remove_file(&lock_path).unwrap();
    assert!(matches!(
        access_token(&server.client(), &login, None).await,
        Err(TokenError::LoggedOut { .. })
    ));
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn refresh_never_exposes_a_previously_rejected_access_token() {
    let (server, _tmp, login) = setup().await;
    let known_rejected = Secret::new("access-secret-1");
    mark_rejected(&login, &known_rejected);
    assert!(matches!(
        access_token(&server.client(), &login, None).await,
        Err(TokenError::LoggedOut { .. })
    ));
    assert!(
        store::backend(&login)
            .unwrap()
            .load()
            .await
            .unwrap()
            .unwrap()
            .rejects(&known_rejected)
    );
    assert_eq!(server.refresh_count(), 1);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn file_load_requires_directory_sync_and_recovers_without_replacement() {
    let (_server, tmp, login) = setup().await;
    let backend = store::backend(&login).unwrap();
    let failure =
        crate::persistence::DirectorySyncFailure::after(&tmp.path().join("credentials"), 0);
    let Err(error) = backend.load().await else {
        panic!("FileStore must refuse a credential when its directory cannot be synced");
    };
    let message = error.to_string();
    assert!(!message.contains("secret"));
    assert!(!message.contains(&tmp.path().display().to_string()));
    drop(failure);
    assert!(backend.load().await.unwrap().is_some());
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn published_rotation_in_another_process_requires_directory_sync_before_use() {
    let (server, tmp, login) = setup().await;
    let backend = store::backend(&login).unwrap();
    let mut credential = backend.load().await.unwrap().unwrap();
    let response = serde_json::from_value(serde_json::json!({"access_token":"durable-access", "refresh_token":"durable-refresh", "token_type":"Bearer", "expires_in":600})).unwrap();
    credential.rotate(response).unwrap();
    let path = store::credential_path(&login).unwrap();
    // The generation marker sync succeeds. The credential's final rename
    // happens before the next directory sync fails in the real FileStore save.
    let failure = crate::persistence::DirectorySyncFailure::after(path.parent().unwrap(), 1);
    let previous_generation = store::generation(&login).await;
    assert!(backend.save(&credential).await.is_err());
    assert_ne!(store::generation(&login).await, previous_generation);
    assert_eq!(
        std::fs::read(&path).unwrap(),
        serde_json::to_vec(&credential).unwrap()
    );
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "tokens::durability_tests::subprocess_durable_read_helper",
            "--nocapture",
        ])
        .env("WSMP_TEST_DURABLE_DATA", tmp.path())
        .env("WSMP_TEST_DURABLE_ORIGIN", server.origin())
        .spawn()
        .unwrap();
    assert!(
        tokio::task::spawn_blocking(move || child.wait().unwrap())
            .await
            .unwrap()
            .success()
    );
    drop(failure);
    assert!(
        backend
            .load()
            .await
            .unwrap()
            .unwrap()
            .rejects(&Secret::new("durable-access"))
    );
    assert_eq!(server.refresh_count(), 0);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn subprocess_durable_read_helper() {
    let Some(data) = std::env::var_os("WSMP_TEST_DURABLE_DATA") else {
        return;
    };
    let login = LoginRef::new(
        "wsmp",
        std::path::Path::new(&data),
        code_config::ProviderAuth {
            kind: code_config::AuthKind::Wsmp,
            origin: std::env::var("WSMP_TEST_DURABLE_ORIGIN").unwrap(),
            store: CredentialStoreKind::File,
        },
    );
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let failure =
        crate::persistence::DirectorySyncFailure::after(&login.data_dir().join("credentials"), 0);
    assert!(
        matches!(
            access_token(&client, &login, None).await,
            Err(TokenError::Store(_))
        ),
        "a fresh process must not expose the published token while its directory sync fails"
    );
    assert!(cached(&login, None, &store::generation(&login).await).is_none());
    drop(failure);
    let token = access_token(&client, &login, None).await.unwrap();
    assert!(token == Secret::new("durable-access"));
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn invalid_grant_survives_delete_failure_and_never_refreshes_again() {
    let (server, _tmp, login) = setup().await;
    let old = access_token(&server.client(), &login, None).await.unwrap();
    let backend = CleanupFailure {
        inner: store::backend(&login).unwrap(),
        load_fails: AtomicBool::new(false),
        generation: store::credential_path(&login)
            .unwrap()
            .with_extension("gen"),
    };
    let generation = store::generation(&login).await;
    server.invalid_refresh();
    let guard = store::lock(&login).await.unwrap();
    let error = refresh_locked(&server.client(), &login, Some(&old), &backend)
        .await
        .unwrap_err();
    assert_eq!(error.to_string(), "unlock store before logout");
    assert_ne!(store::generation(&login).await, generation);
    assert!(cached(&login, None, &store::generation(&login).await).is_none());
    let requests = server.refresh_count();
    for rejected in [None, Some(&old)] {
        assert!(matches!(
            refresh_locked(&server.client(), &login, rejected, &backend).await,
            Err(TokenError::LoggedOut { .. })
        ));
    }
    drop(guard);
    assert!(matches!(
        access_token(&server.client(), &login, None).await,
        Err(TokenError::LoggedOut { .. })
    ));
    assert_eq!(server.refresh_count(), requests);
}

#[tokio::test]
#[cfg_attr(windows, ignore = "requires wsmp credential persistence")]
async fn logout_revokes_retained_rotation_even_when_deletion_fails() {
    let (server, _tmp, login) = setup().await;
    struct CannotSave(Box<dyn CredentialStore>);
    #[async_trait::async_trait]
    impl CredentialStore for CannotSave {
        async fn load(&self) -> Result<Option<store::Credential>, LoginError> {
            self.0.load().await
        }
        async fn save(&self, _: &store::Credential) -> Result<(), LoginError> {
            Err(LoginError::Store("unlock store".into()))
        }
        async fn delete(&self) -> Result<(), LoginError> {
            Err(LoginError::Store("unlock store".into()))
        }
    }
    let backend = CannotSave(store::backend(&login).unwrap());
    let _guard = store::lock(&login).await.unwrap();
    assert!(
        refresh_locked(&server.client(), &login, None, &backend)
            .await
            .is_err()
    );
    assert!(pending_for(&login).is_some());
    assert!(
        crate::session::cleanup(&server.client(), &login, vec![Box::new(backend)])
            .await
            .is_err()
    );
    assert!(server.saw_revocation("refresh-secret-1"));
    assert!(pending_for(&login).is_none());
}

#[tokio::test(start_paused = true)]
async fn production_drain_outlasts_a_slow_refresh_and_save() {
    // A refresh reply after 25 s and a 25 s keychain save: 50 s, beyond the
    // old 45 s bound, within the per-operation bounds the drain is built from.
    let saved = Arc::new(AtomicBool::new(false));
    let flag = saved.clone();
    let _work = crate::owned::spawn(async move {
        tokio::time::sleep(crate::owned::HTTP_TIMEOUT - Duration::from_secs(5)).await;
        tokio::time::sleep(crate::owned::STORE_TIMEOUT - Duration::from_secs(5)).await;
        flag.store(true, Ordering::SeqCst);
    });
    let start = tokio::time::Instant::now();
    drain(crate::SHUTDOWN_TIMEOUT).await;
    assert!(
        saved.load(Ordering::SeqCst),
        "drain returned before the save"
    );
    assert!(start.elapsed() >= Duration::from_secs(50));
}
