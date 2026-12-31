use crate::{
    LoginError, LoginOutcome, LoginRequest, LoginUi, LogoutOutcome, LogoutRequest, Notice,
    Question, discover, flow, parse_instance, provider,
    store::{self, Credential},
};
use code_config::{AuthKind, LoginRef, ProviderAuth};
use tokio_util::sync::CancellationToken;

/// Connect an instance, save its credential, then install a provider with its models.
pub async fn login(
    client: &reqwest::Client,
    request: LoginRequest,
    ui: &dyn LoginUi,
    cancel: &CancellationToken,
) -> Result<LoginOutcome, LoginError> {
    store::require_supported()?;
    login_inner(client, request, ui, cancel, None).await
}

pub(crate) async fn login_inner(
    client: &reqwest::Client,
    request: LoginRequest,
    ui: &dyn LoginUi,
    cancel: &CancellationToken,
    settings: Option<(code_config::CredentialStoreKind, crate::Flow)>,
) -> Result<LoginOutcome, LoginError> {
    let origin = parse_instance(&request.instance)?;
    let direct_client = crate::http::client_for(client, origin.as_str())?;
    let client = &direct_client;
    let instance = tokio::select! { biased; _ = cancel.cancelled() => return Err(LoginError::Cancelled), result = discover(client, &origin) => result? };
    let confirmed = tokio::select! { biased;
        _ = cancel.cancelled() => return Err(LoginError::Cancelled),
        confirmed = ui.ask(Question::ConfirmOrigin { origin: origin.to_string() }) => confirmed,
    };
    if !confirmed {
        return Err(LoginError::Cancelled);
    }
    let (id, revision) = tokio::select! { biased;
        _ = cancel.cancelled() => return Err(LoginError::Cancelled),
        chosen = provider::choose_id(&request.config_dir, &request.data_dir, request.provider_id, &instance, ui) => chosen?,
    };
    let (kind, flow) = match settings {
        Some(settings) => settings,
        None => (
            store::choose_kind().await?,
            flow::choose_flow(request.force_device, &|key| std::env::var(key).ok()),
        ),
    };
    ui.notice(Notice::Status(match kind {
        code_config::CredentialStoreKind::Keychain => {
            "The token will be stored in the keychain (Secret Service)".into()
        }
        code_config::CredentialStoreKind::File => format!(
            "The token will be stored in {} (0600)",
            request
                .data_dir
                .join("credentials")
                .join(format!("{id}.json"))
                .display()
        ),
    }));
    let machine = request.machine_name.unwrap_or_else(hostname);
    let machine: String = machine
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect();
    let mut pending = flow::authorize(client, &instance, flow, &machine, ui, cancel).await?;
    let models = tokio::select! { biased;
        _ = cancel.cancelled() => Err(LoginError::Cancelled),
        result = provider::models(pending.credential().authenticate(client.get(crate::contract::models_url(instance.model_api())))) => result,
    };
    let models = match models {
        Ok(models) if !cancel.is_cancelled() => models,
        result => {
            if !pending.revoke().await {
                revocation_notice(ui);
            }
            return Err(result.err().unwrap_or(LoginError::Cancelled));
        }
    };
    let reference = LoginRef::new(
        &id,
        &request.data_dir,
        ProviderAuth {
            kind: AuthKind::Wsmp,
            origin: origin.to_string(),
            store: kind,
        },
    );
    // Dropping the front end's future detaches this transaction; it cannot
    // interrupt save, rollback, or revocation while the provider lock is held.
    let (result, revoke_failed, cleanup_failed, kept_working) = crate::owned::spawn(async move {
        let mut revoke_failed = false;
        let mut cleanup_failed = false;
        let mut kept_working = false;
        let config_guard = provider::lock(&request.config_dir, &id).await;
        let guard = store::lock(&reference).await;
        let result = async {
            let _config_guard = config_guard.as_ref().map_err(|_| LoginError::Config("provider is busy or unavailable; run login again".into()))?;
            let _guard = guard.as_ref().map_err(|error| token_store(error.clone()))?;
            if provider::revision(&request.config_dir, &id).await? != revision {
                return Err(LoginError::Config(format!(
                    "another login changed providers/{id}.json; run the login again"
                )));
            }
            let backend = store::backend(&reference)?;
            let (replaced, recovery_failed) = previous(&request.config_dir, &request.data_dir, &reference).await?;
            revoke_failed |= recovery_failed;
            let prior = replaced.iter().find(|(_, _, elsewhere)| !elsewhere);
            let installed = install_transaction(
                backend.as_ref(),
                pending.credential(),
                prior,
                provider::write(&request.config_dir, &request.data_dir, &id, &instance, kind, models, revision),
            )
            .await;
            let models = match installed {
                Ok(models) => models,
                Err((error, restore_failed)) => {
                    if restore_failed {
                        let recovery = recover_failed_install(&request.config_dir, &reference, backend.as_ref(), &mut pending).await;
                        kept_working = recovery.0;
                        cleanup_failed |= recovery.1;
                        return Err(LoginError::Store("could not restore the old credential; revoke the old login in the wsmp dashboard and run /login wsmp again".into()));
                    }
                    return Err(error);
                }
            };
            pending.disarm();
            for previous in replaced {
                let (revocation, cleanup) = retire_previous(previous, pending.client()).await;
                revoke_failed |= revocation;
                cleanup_failed |= cleanup;
            }
            crate::tokens::forget(&reference);
            Ok(LoginOutcome {
                provider_id: id,
                origin: origin.to_string(),
                models,
                store: kind,
                flow,
            })
        }
        .await;
        if result.is_err() && !kept_working {
            revoke_failed |= !pending.revoke().await;
        }
        drop(guard);
        (result, revoke_failed, cleanup_failed, kept_working)
    })
    .await
    .map_err(|_| {
        LoginError::Store(
            "login installation interrupted; check the provider and run login again".into(),
        )
    })?;
    if kept_working {
        ui.notice(Notice::Status("the working new credential was kept; revoke the old login in the wsmp dashboard and run /login wsmp again".into()));
    }
    if revoke_failed {
        revocation_notice(ui);
    }
    if cleanup_failed {
        keychain_notice(ui);
    }
    result
}

/// Re-fetch the model list with the stored login and merge it into the
/// provider file: server-owned fields take the server's current values,
/// hand-set fields survive. Any failure (server unreachable, login ended,
/// unwritable files) is silent and leaves the provider file as it is, so
/// callers can run this in the background without surfacing errors.
pub async fn refresh(
    client: &reqwest::Client,
    config_dir: &std::path::Path,
    login: &LoginRef,
) -> Result<(), LoginError> {
    let _ = refresh_inner(client, config_dir, login).await;
    Ok(())
}

async fn refresh_inner(
    client: &reqwest::Client,
    config_dir: &std::path::Path,
    login: &LoginRef,
) -> Result<(), LoginError> {
    let origin = parse_instance(login.origin())?;
    let direct_client = crate::http::client_for(client, origin.as_str())?;
    let token = crate::tokens::access_token(&direct_client, login, None)
        .await
        .map_err(|error| LoginError::Store(error.to_string()))?;
    let url = crate::contract::models_url(&crate::contract::resource(origin.as_str()));
    let models = provider::models(direct_client.get(&url).bearer_auth(token.expose())).await?;
    provider::server_models::refresh_models(
        config_dir,
        login.data_dir(),
        login.provider_id(),
        &models,
    )
    .await
}

/// Revoke the grant and remove its credential, then offer to remove the provider.
pub async fn logout(
    client: &reqwest::Client,
    request: LogoutRequest,
    ui: &dyn LoginUi,
) -> Result<LogoutOutcome, LoginError> {
    store::require_supported()?;
    logout_transaction(client, request, ui, |reference, _| async move {
        // Include orphan keychain items only when an available service can own
        // them; a provider declaring keychain always retains actionable errors.
        store::recovery_backends(&reference).await
    })
    .await
}
#[cfg(test)]
pub(crate) async fn logout_with_stores<F>(
    client: &reqwest::Client,
    request: LogoutRequest,
    ui: &dyn LoginUi,
    stores: F,
) -> Result<LogoutOutcome, LoginError>
where
    F: FnOnce(&LoginRef, bool) -> Result<Vec<Box<dyn store::CredentialStore>>, LoginError>
        + Send
        + 'static,
{
    logout_transaction(client, request, ui, move |reference, recover| {
        std::future::ready(stores(&reference, recover))
    })
    .await
}
async fn logout_transaction<F, Fut>(
    client: &reqwest::Client,
    request: LogoutRequest,
    ui: &dyn LoginUi,
    stores: F,
) -> Result<LogoutOutcome, LoginError>
where
    F: FnOnce(LoginRef, bool) -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<Vec<Box<dyn store::CredentialStore>>, LoginError>>
        + Send,
{
    let id = request.provider_id.unwrap_or_else(|| "wsmp".into());
    // Snapshot provider identity and hash under the config lock; keeping the
    // open file prevents inode reuse while the removal question is displayed.
    provider::validate_id(&id)?;
    let initial_lock = provider::logout_lock(&request.config_dir, &id).await?;
    let can_remove = initial_lock.is_some();
    if !can_remove {
        ui.notice(Notice::Status(format!(
            "could not create the provider lock (read-only or inaccessible providers/); remove providers/{id}.json yourself if you want"
        )));
    }
    let revision = provider::revision(&request.config_dir, &id).await?;
    let original = provider::open_snapshot(&provider::path(&request.config_dir, &id)?).ok();
    let known = provider::read_login(&request.config_dir, &request.data_dir, &id).await;
    let recover = known.is_err();
    let reference = known.unwrap_or_else(|_| {
        LoginRef::new(
            &id,
            &request.data_dir,
            ProviderAuth {
                kind: AuthKind::Wsmp,
                origin: "http://localhost".into(),
                store: code_config::CredentialStoreKind::File,
            },
        )
    });
    let client = client.clone();
    let cleanup_reference = reference.clone();
    let (revoked, deleted, generation) = crate::owned::spawn(async move {
        let _config_guard = initial_lock;
        let _guard = store::lock(&cleanup_reference).await.map_err(token_store)?;
        let stores = stores(cleanup_reference.clone(), recover).await?;
        let (revoked, deleted) = cleanup(&client, &cleanup_reference, stores).await?;
        Ok::<_, LoginError>((
            revoked,
            deleted,
            store::generation(&cleanup_reference).await,
        ))
    })
    .await
    .map_err(|_| LoginError::Store("logout interrupted; run logout again".into()))??;
    if !revoked {
        revocation_notice(ui);
    }
    if !deleted {
        keychain_notice(ui);
    }
    // No credential lock is held while the user decides about configuration.
    let requested = can_remove
        && revision.is_some()
        && ui.ask(Question::RemoveProvider { id: id.clone() }).await;
    let removed = if requested {
        let config = request.config_dir;
        let removal_id = id.clone();
        crate::owned::spawn(async move {
            let _config_guard = provider::lock(&config, &removal_id).await?;
            let _guard = store::lock(&reference).await.map_err(token_store)?;
            let path = provider::path(&config, &removal_id)?;
            let unchanged = provider::revision(&config, &removal_id).await? == revision
                && store::generation(&reference).await == generation
                && original
                    .as_ref()
                    .is_some_and(|file| provider::same_file(file, &path));
            if unchanged {
                tokio::fs::remove_file(path).await.map_err(|_| {
                    LoginError::Config(
                        "could not remove the provider file; remove it manually".into(),
                    )
                })?;
            }
            Ok::<_, LoginError>(unchanged)
        })
        .await
        .map_err(|_| {
            LoginError::Config("provider removal interrupted; check the provider file".into())
        })??
    } else {
        false
    };
    if requested && !removed {
        ui.notice(Notice::Status(format!(
            "providers/{id}.json changed since logout started; kept it"
        )));
    }
    Ok(LogoutOutcome {
        provider_id: id,
        revoked,
        provider_removed: removed,
        credential_deleted: deleted,
    })
}

pub(crate) async fn cleanup(
    client: &reqwest::Client,
    reference: &LoginRef,
    stores: Vec<Box<dyn store::CredentialStore>>,
) -> Result<(bool, bool), LoginError> {
    let mut revoked = false;
    let mut failed = !crate::tokens::revoke_pending(client, reference).await;
    let mut deleted = true;
    for (index, backend) in stores.into_iter().enumerate() {
        if let Ok(credentials) = backend.load_all().await {
            for credential in credentials {
                if credential
                    .recovery_backend(
                        reference.provider_id(),
                        reference.data_dir(),
                        code_config::CredentialStoreKind::File,
                    )
                    .is_ok()
                {
                    let success = credential.revoke(client).await;
                    revoked |= success;
                    failed |= !success;
                } else {
                    failed = true;
                }
            }
        }
        if let Err(error) = backend.delete().await {
            if index == 0 {
                return Err(error);
            }
            deleted = false;
        }
    }
    crate::tokens::forget(reference);
    Ok((revoked && !failed, deleted))
}
fn keychain_notice(ui: &dyn LoginUi) {
    ui.notice(Notice::Status("the keychain item could not be removed; unlock the keychain and run logout again, or revoke the login in the wsmp dashboard".into()));
}

type Previous = (Credential, Box<dyn store::CredentialStore>, bool);
pub(crate) async fn retire_previous(previous: Previous, client: &reqwest::Client) -> (bool, bool) {
    let (old, backend, elsewhere) = previous;
    let revoke_failed = !old.revoke(client).await;
    let cleanup_failed = elsewhere && backend.delete().await.is_err();
    (revoke_failed, cleanup_failed)
}
#[cfg(test)]
pub(crate) async fn install<T>(
    backend: &dyn store::CredentialStore,
    credential: &Credential,
    previous: Option<&Previous>,
    publish: impl std::future::Future<Output = Result<T, LoginError>>,
) -> Result<T, LoginError> {
    install_transaction(backend, credential, previous, publish)
        .await
        .map_err(|(error, _)| error)
}
async fn install_transaction<T>(
    backend: &dyn store::CredentialStore,
    credential: &Credential,
    previous: Option<&Previous>,
    publish: impl std::future::Future<Output = Result<T, LoginError>>,
) -> Result<T, (LoginError, bool)> {
    let installed = async {
        backend.save(credential).await?;
        publish.await
    }
    .await;
    match installed {
        Ok(value) => Ok(value),
        Err(error) => {
            let rollback = match previous {
                Some((old, old_backend, false)) => old_backend.save(old).await,
                _ => backend.delete().await,
            };
            match rollback {
                Ok(()) => Err((error, false)),
                Err(restore) => Err((restore, true)),
            }
        }
    }
}
// After a failed restoration, decide against the actual installed tokens and
// provider origin while both config and credential locks remain held.
async fn recover_failed_install(
    config: &std::path::Path,
    reference: &LoginRef,
    backend: &dyn store::CredentialStore,
    pending: &mut flow::Grant,
) -> (bool, bool) {
    let contains_new = backend
        .load()
        .await
        .ok()
        .flatten()
        .is_some_and(|saved| saved.same_tokens(pending.credential()));
    let names_new = provider::read_login(config, reference.data_dir(), reference.provider_id())
        .await
        .is_ok_and(|current| {
            current.origin() == reference.origin() && current.store() == reference.store()
        });
    if names_new {
        if !contains_new {
            // Restoration can fail after changing bytes. Repair toward the
            // provider that remains published, and never revoke that grant.
            let _ = backend.save(pending.credential()).await;
        }
        pending.disarm();
        (true, false)
    } else {
        // A failed fsync may already have restored old tokens. Do not delete them.
        (false, contains_new && backend.delete().await.is_err())
    }
}

/// The credential of the provider a login is about to replace, if it has
/// one, and whether it lives somewhere the new credential does not overwrite.
async fn previous(
    config: &std::path::Path,
    data: &std::path::Path,
    new: &LoginRef,
) -> Result<(Vec<Previous>, bool), LoginError> {
    let old = provider::read_login(config, data, new.provider_id())
        .await
        .ok();
    let fallback = LoginRef::new(
        new.provider_id(),
        data,
        ProviderAuth {
            kind: AuthKind::Wsmp,
            origin: new.origin().into(),
            store: code_config::CredentialStoreKind::File,
        },
    );
    let stores = match old.as_ref() {
        Some(old) => store::backend(old).map(|backend| vec![backend]),
        None => store::recovery_backends(&fallback).await,
    };
    let stores = match stores {
        Ok(stores) => stores,
        Err(_) => return Ok((Vec::new(), true)),
    };
    let mut found = Vec::new();
    let mut incomplete = false;
    for (index, backend) in stores.into_iter().enumerate() {
        let credentials = match backend.load_all().await {
            Ok(credentials) => credentials,
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        for credential in credentials {
            let source = old.as_ref().map_or(
                if index == 0 {
                    code_config::CredentialStoreKind::File
                } else {
                    code_config::CredentialStoreKind::Keychain
                },
                LoginRef::store,
            );
            let elsewhere = source != new.store()
                || (source == code_config::CredentialStoreKind::Keychain
                    && credential.validate(new).is_err());
            match credential.recovery_backend(new.provider_id(), data, source) {
                Ok(scoped) => found.push((credential, scoped, elsewhere)),
                Err(_) => incomplete = true,
            }
        }
    }
    Ok((found, incomplete))
}
fn revocation_notice(ui: &dyn LoginUi) {
    ui.notice(Notice::Status(
        "could not revoke the grant; revoke it in the wsmp dashboard's Connected apps page".into(),
    ));
}
fn token_store(_: crate::TokenError) -> LoginError {
    LoginError::Store(
        "credential is busy or unavailable; check data directory permissions and try again".into(),
    )
}
fn hostname() -> String {
    #[cfg(unix)]
    {
        let mut bytes = [0u8; 256];
        // SAFETY: the pointer is writable for the supplied buffer length.
        if unsafe { libc::gethostname(bytes.as_mut_ptr().cast(), bytes.len()) } == 0 {
            let end = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
            return String::from_utf8_lossy(&bytes[..end]).into_owned();
        }
    }
    "unknown".into()
}

#[cfg(test)]
#[path = "session_recovery_tests.rs"]
mod recovery_tests;
