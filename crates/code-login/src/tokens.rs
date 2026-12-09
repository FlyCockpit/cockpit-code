use crate::{
    Secret, TokenError,
    store::{self, CredentialStore},
};
use code_config::{CredentialStoreKind, LoginRef};
use std::{
    collections::HashMap,
    sync::{Mutex, OnceLock},
};

/// Return a usable access token, saving every rotated refresh token first.
pub async fn access_token(
    client: &reqwest::Client,
    login: &LoginRef,
    rejected: Option<&Secret>,
) -> Result<Secret, TokenError> {
    store::require_supported().map_err(store_error)?;
    let generation = store::generation(login).await;
    if let Some(token) = cached(login, rejected, &generation) {
        return Ok(token);
    }
    let client = client.clone();
    let login = login.clone();
    let rejected = rejected.cloned();
    // A cancelled request must not drop a rotated token before durable save.
    crate::owned::spawn(async move {
        let _guard = store::lock(&login).await?;
        let backend = store::backend(&login).map_err(store_error)?;
        let result = refresh_locked(&client, &login, rejected.as_ref(), backend.as_ref()).await;
        match &result {
            Ok((token, expires_at)) => {
                if let Some(generation) = store::generation(&login).await {
                    cache().insert(key(&login), (token.clone(), *expires_at, generation));
                }
            }
            Err(TokenError::LoggedOut { .. }) => forget(&login),
            Err(_) => {}
        }
        result.map(|(token, _)| token)
    })
    .await
    .map_err(|_| {
        TokenError::Store("credential refresh interrupted; run /login wsmp again".into())
    })?
}

// A cache hit reads only the non-secret marker, without a lock or keychain call.
type CacheKey = (std::path::PathBuf, String, String, bool);
type CacheEntry = (Secret, u64, Vec<u8>);
static CACHE: OnceLock<Mutex<HashMap<CacheKey, CacheEntry>>> = OnceLock::new();
fn key(login: &LoginRef) -> CacheKey {
    (
        std::fs::canonicalize(login.data_dir()).unwrap_or_else(|_| login.data_dir().to_path_buf()),
        login.provider_id().to_owned(),
        login.origin().to_owned(),
        login.store() == CredentialStoreKind::Keychain,
    )
}
fn cache() -> std::sync::MutexGuard<'static, HashMap<CacheKey, CacheEntry>> {
    CACHE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}
fn cached(
    login: &LoginRef,
    rejected: Option<&Secret>,
    generation: &Option<Vec<u8>>,
) -> Option<Secret> {
    if pending_for(login).is_some() {
        return None;
    }
    let cache = cache();
    let (token, expires_at, seen) = cache.get(&key(login))?;
    (generation.as_ref() == Some(seen)
        && *expires_at > store::now().saturating_add(60)
        && rejected != Some(token)
        && !is_rejected(login, token))
    .then(|| token.clone())
}
pub(crate) fn forget(login: &LoginRef) {
    let _ = cache().remove(&key(login));
}

// Exact tokens stay rejected for this process even if store cleanup fails. A
// replacement login remains usable because its token has a different identity.
#[derive(Default)]
struct Rejected {
    access: Vec<Secret>,
    terminal: Vec<store::Credential>,
}
fn rejections() -> std::sync::MutexGuard<'static, HashMap<CacheKey, Rejected>> {
    static REJECTED: OnceLock<Mutex<HashMap<CacheKey, Rejected>>> = OnceLock::new();
    REJECTED
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}
fn mark_rejected(login: &LoginRef, token: &Secret) {
    forget(login);
    let mut map = rejections();
    let tokens = &mut map.entry(key(login)).or_default().access;
    if !tokens.contains(token) {
        tokens.push(token.clone());
    }
}
fn is_rejected(login: &LoginRef, token: &Secret) -> bool {
    rejections()
        .get(&key(login))
        .is_some_and(|tokens| tokens.access.contains(token))
}
fn credential_rejected(login: &LoginRef, credential: &store::Credential) -> bool {
    rejections().get(&key(login)).is_some_and(|tokens| {
        tokens.access.iter().any(|token| credential.rejects(token))
            || tokens
                .terminal
                .iter()
                .any(|old| old.same_tokens(credential))
    })
}

/// End a rejected login without deleting a newer concurrent login or refresh.
pub async fn reject(
    client: &reqwest::Client,
    login: &LoginRef,
    token: &Secret,
) -> Result<(), TokenError> {
    store::require_supported().map_err(store_error)?;
    mark_rejected(login, token);
    let login = login.clone();
    let token = token.clone();
    let client = client.clone();
    crate::owned::spawn(async move {
        let _guard = store::lock(&login).await?;
        let backend = store::backend(&login).map_err(store_error)?;
        reject_locked(&client, &login, &token, backend.as_ref()).await
    })
    .await
    .map_err(|_| TokenError::Store("credential logout interrupted; run /login wsmp again".into()))?
}
pub(crate) async fn reject_locked(
    client: &reqwest::Client,
    login: &LoginRef,
    token: &Secret,
    backend: &dyn CredentialStore,
) -> Result<(), TokenError> {
    mark_rejected(login, token);
    if let Some(credential) = backend.load().await.map_err(store_error)? {
        credential.validate(login).map_err(store_error)?;
        if !credential.rejects(token) {
            return Err(TokenError::Store(
                "the wsmp credential changed during the request; retry with the current login"
                    .into(),
            ));
        }
        credential.revoke(client).await;
        backend.delete().await.map_err(store_error)?;
    }
    forget(login);
    Ok(())
}
// The caller owns both locks. Tests also exercise this with the file lock alone.
pub(crate) async fn refresh_locked(
    client: &reqwest::Client,
    login: &LoginRef,
    rejected: Option<&Secret>,
    backend: &dyn CredentialStore,
) -> Result<(Secret, u64), TokenError> {
    let logged_out = || TokenError::LoggedOut {
        provider_id: login.provider_id().into(),
    };
    retry_pending_locked(login, backend).await?;
    let mut credential = backend
        .load()
        .await
        .map_err(store_error)?
        .ok_or_else(logged_out)?;
    credential.validate(login).map_err(store_error)?;
    if credential_rejected(login, &credential) {
        return Err(logged_out());
    }
    if let Some(current) = credential.current(rejected) {
        return Ok(current);
    }
    let reply = credential
        .request_refresh(client)
        .await
        .map_err(|_| unavailable())?;
    if !reply.success() {
        if matches!(reply.status().as_u16(), 400 | 401) && reply.oauth_error() == "invalid_grant" {
            // Terminal rejection survives a locked or broken store. Invalidate
            // other processes' caches before trying the fallible deletion.
            forget(login);
            rejections()
                .entry(key(login))
                .or_default()
                .terminal
                .push(credential.clone());
            // Both stores bump the generation before physical deletion. A
            // failure of either step must leave this tombstone intact.
            backend.delete().await.map_err(store_error)?;
            return Err(logged_out());
        }
        return Err(unavailable());
    }
    let tokens = reply.json().map_err(|_| unavailable())?;
    let original = credential.clone();
    let rotated = credential.rotate(tokens).map_err(|_| unavailable())?;
    // A process crash after server rotation but before this save can still lose
    // the new refresh token. The server permits retries with the old token for
    // 30 seconds; after that reuse ends the grant and requires a new login.
    if let Err(error) = backend.save(&credential).await {
        let generation = store::generation(login).await;
        pending_map().insert(
            key(login),
            Pending {
                login: login.clone(),
                credential,
                original,
                generation,
            },
        );
        forget(login);
        return Err(store_error(error));
    }
    if is_rejected(login, &rotated.0) {
        return Err(logged_out());
    }
    Ok(rotated)
}
fn unavailable() -> TokenError {
    TokenError::Unavailable(
        "could not refresh the wsmp login; try again or contact the instance admin".into(),
    )
}
fn store_error(error: crate::LoginError) -> TokenError {
    TokenError::Store(error.to_string())
}

/// Describe credential presence without formatting its contents.
pub async fn describe(login: &LoginRef) -> String {
    if let Err(error) = store::require_supported() {
        return error.to_string();
    }
    if !crate::parse_instance(login.origin()).is_ok_and(|origin| origin.as_str() == login.origin())
    {
        return "invalid wsmp login origin; fix the provider configuration".into();
    }
    let location = match login.store() {
        CredentialStoreKind::Keychain => "the keychain (Secret Service)".to_owned(),
        CredentialStoreKind::File => match store::credential_path(login) {
            Ok(path) => format!("{} (0600)", path.display()),
            Err(_) => return "invalid wsmp provider id; fix the provider configuration".into(),
        },
    };
    let presence = match store::backend(login) {
        Ok(store) => match store.load().await {
            Ok(Some(credential)) if credential.validate(login).is_ok() => "present",
            Ok(None) => "missing — run cockpit-code login wsmp",
            _ => "unavailable — unlock the store or log in again",
        },
        Err(_) => "unavailable — check the provider configuration",
    };
    format!(
        "login wsmp {}: credential in {location}, {presence}",
        login.origin()
    )
}

#[derive(Clone)]
struct Pending {
    login: LoginRef,
    credential: store::Credential,
    original: store::Credential,
    generation: Option<Vec<u8>>,
}
fn pending_map() -> std::sync::MutexGuard<'static, HashMap<CacheKey, Pending>> {
    static PENDING: OnceLock<Mutex<HashMap<CacheKey, Pending>>> = OnceLock::new();
    PENDING
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}
fn pending_for(login: &LoginRef) -> Option<Pending> {
    pending_map().get(&key(login)).cloned()
}
// The provider lock serializes the marker check, stored identity, and save.
// Never revoke an unsaved rotation: another process may have recovered precisely
// that pair through the server's idempotent refresh grace response.
async fn retry_pending_locked(
    login: &LoginRef,
    backend: &dyn CredentialStore,
) -> Result<(), TokenError> {
    let Some(pending) = pending_for(login) else {
        return Ok(());
    };
    if store::generation(login).await != pending.generation {
        pending_map().remove(&key(login));
        return Ok(());
    }
    let stored = backend.load().await.map_err(store_error)?;
    let matches = stored.as_ref().is_some_and(|stored| {
        stored.same_tokens(&pending.original) || stored.same_tokens(&pending.credential)
    });
    if !matches {
        pending_map().remove(&key(login));
        return Ok(());
    }
    // Even if rename published the rotated pair before a directory-fsync error,
    // save again to establish durability before exposing its access token.
    match backend.save(&pending.credential).await {
        Ok(()) => {
            pending_map().remove(&key(login));
            Ok(())
        }
        Err(error) => {
            let generation = store::generation(login).await;
            pending_map().insert(
                key(login),
                Pending {
                    generation,
                    ..pending
                },
            );
            Err(store_error(error))
        }
    }
}
async fn retry_pending() {
    let logins: Vec<_> = pending_map()
        .values()
        .map(|pending| pending.login.clone())
        .collect();
    for login in &logins {
        let Ok(_guard) = store::lock(login).await else {
            continue;
        };
        if let Ok(backend) = store::backend(login) {
            let _ = retry_pending_locked(login, backend.as_ref()).await;
        }
    }
}

/// Wait for credential work and retry unpublished rotations before shutdown.
pub async fn drain(timeout: std::time::Duration) {
    let _ = tokio::time::timeout(timeout, async {
        crate::owned::wait().await;
        let _ = crate::owned::spawn(retry_pending()).await;
        crate::owned::wait().await;
    })
    .await;
}

pub(crate) async fn revoke_pending(client: &reqwest::Client, login: &LoginRef) -> bool {
    let target = key(login);
    let pending = {
        let mut map = pending_map();
        let keys: Vec<_> = map
            .keys()
            .filter(|key| key.0 == target.0 && key.1 == target.1)
            .cloned()
            .collect();
        keys.into_iter()
            .filter_map(|key| map.remove(&key))
            .collect::<Vec<_>>()
    };
    let mut revoked = true;
    for pending in pending {
        revoked &= pending.credential.revoke(client).await;
    }
    revoked
}

#[cfg(test)]
#[path = "tokens_durability_tests.rs"]
mod durability_tests;
