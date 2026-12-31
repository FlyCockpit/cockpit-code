mod file;
mod generation;
mod keychain;
mod lock;

use crate::{
    Instance, LoginError, Secret,
    contract::{self, TokenResponse},
    http,
};
use code_config::{CredentialStoreKind, LoginRef};
pub(crate) use lock::lock;
#[cfg(test)]
pub(crate) use lock::{LOCK_BUSY, lock_file};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Credential {
    version: u32,
    origin: String,
    client_id: String,
    token_endpoint: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    revocation_endpoint: Option<String>,
    #[serde(with = "secret_json")]
    refresh_token: Secret,
    #[serde(with = "secret_json")]
    access_token: Secret,
    access_expires_at: u64,
    scope: String,
}
mod secret_json {
    use super::*;
    pub fn serialize<S: serde::Serializer>(
        value: &Secret,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(value.expose())
    }
    pub fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Secret, D::Error> {
        String::deserialize(deserializer).map(Secret::new)
    }
}
impl Credential {
    pub(crate) fn new(instance: &Instance, tokens: TokenResponse) -> Result<Self, LoginError> {
        let (access_token, refresh_token, expires, scope) = tokens.into_tokens()?;
        Ok(Self {
            version: 1,
            origin: instance.origin().to_string(),
            client_id: instance.oauth().client_id().into(),
            token_endpoint: instance.metadata().token().into(),
            revocation_endpoint: instance.metadata().revoke().map(str::to_owned),
            access_token,
            refresh_token,
            access_expires_at: now().saturating_add(expires),
            scope,
        })
    }
    /// The login this credential itself names, once it proves valid for it.
    fn recovery_login(
        &self,
        id: &str,
        data: &std::path::Path,
        kind: CredentialStoreKind,
    ) -> Result<LoginRef, LoginError> {
        let login = LoginRef::new(
            id,
            data,
            code_config::ProviderAuth {
                kind: code_config::AuthKind::Wsmp,
                origin: self.origin.clone(),
                store: kind,
            },
        );
        self.validate(&login)?;
        Ok(login)
    }
    pub(crate) fn validate(&self, login: &LoginRef) -> Result<(), LoginError> {
        let fail =
            || LoginError::Store("credential does not match this provider; log in again".into());
        let origin = crate::parse_instance(login.origin()).map_err(|_| fail())?;
        if self.version != 1
            || self.origin != login.origin()
            || self.origin != origin.as_str()
            || self.client_id != contract::CLIENT_ID
            || self.refresh_token.expose().is_empty()
            || self.access_token.expose().is_empty()
        {
            return Err(fail());
        }
        origin.check_url(&self.token_endpoint).map_err(|_| fail())?;
        if let Some(url) = &self.revocation_endpoint {
            origin.check_url(url).map_err(|_| fail())?;
        }
        Ok(())
    }
    /// Keep expiry and rejection policy with the token it protects: the
    /// usable token and when it expires (unix seconds).
    pub(crate) fn current(&self, rejected: Option<&Secret>) -> Option<(Secret, u64)> {
        let fresh = self.access_expires_at > now().saturating_add(60);
        let newer = rejected.is_some_and(|token| token != &self.access_token)
            && self.access_expires_at > now();
        if (fresh && rejected != Some(&self.access_token)) || newer {
            Some((self.access_token.clone(), self.access_expires_at))
        } else {
            None
        }
    }
    pub(crate) fn same_tokens(&self, other: &Self) -> bool {
        self.origin == other.origin
            && self.client_id == other.client_id
            && self.token_endpoint == other.token_endpoint
            && self.revocation_endpoint == other.revocation_endpoint
            && self.access_token == other.access_token
            && self.refresh_token == other.refresh_token
    }
    pub(crate) fn rejects(&self, token: &Secret) -> bool {
        self.access_token == *token
    }
    pub(crate) fn authenticate(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request.bearer_auth(self.access_token.expose())
    }
    pub(crate) async fn request_refresh(
        &self,
        client: &reqwest::Client,
    ) -> Result<http::Reply, LoginError> {
        http::send(
            http::client_for(client, &self.origin)?
                .post(&self.token_endpoint)
                .form(&contract::refresh_form(
                    &self.client_id,
                    &contract::resource(&self.origin),
                    self.refresh_token.expose(),
                )),
        )
        .await
    }
    pub(crate) async fn revoke(&self, client: &reqwest::Client) -> bool {
        let Some(endpoint) = &self.revocation_endpoint else {
            return false;
        };
        let Ok(client) = http::client_for(client, &self.origin) else {
            return false;
        };
        http::send(client.post(endpoint).form(&contract::revocation_form(
            &self.client_id,
            self.refresh_token.expose(),
        )))
        .await
        .is_ok_and(|reply| reply.status() == reqwest::StatusCode::OK)
    }
    pub(crate) fn rotate(&mut self, response: TokenResponse) -> Result<(Secret, u64), LoginError> {
        let (access, refresh, expires, scope) = response.into_tokens()?;
        self.access_token = access;
        self.refresh_token = refresh;
        self.access_expires_at = now().saturating_add(expires);
        self.scope = scope;
        Ok((self.access_token.clone(), self.access_expires_at))
    }
    fn encode(&self) -> Result<Vec<u8>, LoginError> {
        serde_json::to_vec(self).map_err(|_| failure())
    }
    fn decode(bytes: &[u8]) -> Result<Self, LoginError> {
        serde_json::from_slice(bytes)
            .map_err(|_| LoginError::Store("credential is invalid; log in again".into()))
    }
}
pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn failure() -> LoginError {
    LoginError::Store(
        "could not read or save the credential; check data directory permissions and log in again"
            .into(),
    )
}
pub(crate) use crate::persistence::require_secure_storage as require_supported;
pub(crate) fn credential_path(login: &LoginRef) -> Result<PathBuf, LoginError> {
    crate::provider::validate_id(login.provider_id())?;
    Ok(login
        .data_dir()
        .join("credentials")
        .join(format!("{}.json", login.provider_id())))
}

#[async_trait::async_trait]
pub(crate) trait CredentialStore: Send + Sync {
    async fn load(&self) -> Result<Option<Credential>, LoginError>;
    async fn load_all(&self) -> Result<Vec<Credential>, LoginError> {
        Ok(self.load().await?.into_iter().collect())
    }
    async fn save(&self, credential: &Credential) -> Result<(), LoginError>;
    /// Invalidate cached readers before attempting removal, even if it fails.
    async fn delete(&self) -> Result<(), LoginError>;
}
pub(crate) fn backend(login: &LoginRef) -> Result<Box<dyn CredentialStore>, LoginError> {
    require_supported()?;
    crate::provider::validate_id(login.provider_id())?;
    Ok(match login.store() {
        CredentialStoreKind::File => Box::new(file::FileStore::new(credential_path(login)?)),
        CredentialStoreKind::Keychain => {
            crate::persistence::secure_directory(&login.data_dir().join("credentials"))?;
            Box::new(keychain::KeychainStore::new(login)?)
        }
    })
}
/// The backend that owns a recovered credential, which is validated before the
/// backend is opened.
pub(crate) fn recovery_backend(
    credential: &Credential,
    id: &str,
    data: &std::path::Path,
    kind: CredentialStoreKind,
) -> Result<Box<dyn CredentialStore>, LoginError> {
    backend(&credential.recovery_login(id, data, kind)?)
}
pub(crate) use generation::read as generation;
pub(crate) async fn choose_kind() -> Result<CredentialStoreKind, LoginError> {
    choose_with_override(
        std::env::var("COCKPIT_CODE_CREDENTIAL_STORE")
            .ok()
            .as_deref(),
    )
    .await
}
async fn choose_with_override(value: Option<&str>) -> Result<CredentialStoreKind, LoginError> {
    require_supported()?;
    match value {
        Some("file") => return Ok(CredentialStoreKind::File),
        Some("keychain") => {
            if !cfg!(target_os = "linux") {
                return Err(LoginError::Store(
                    "the keychain store is supported only on Linux; set COCKPIT_CODE_CREDENTIAL_STORE=file"
                        .into(),
                ));
            }
            return Ok(CredentialStoreKind::Keychain);
        }
        Some(_) => {
            return Err(LoginError::Store(
                "set COCKPIT_CODE_CREDENTIAL_STORE to file or keychain".into(),
            ));
        }
        None => {}
    }
    if keychain::available().await {
        Ok(CredentialStoreKind::Keychain)
    } else {
        Ok(CredentialStoreKind::File)
    }
}
pub(crate) async fn recovery_backends(
    login: &LoginRef,
) -> Result<Vec<Box<dyn CredentialStore>>, LoginError> {
    require_supported()?;
    let mut stores: Vec<Box<dyn CredentialStore>> =
        vec![Box::new(file::FileStore::new(credential_path(login)?))];
    if login.store() == CredentialStoreKind::Keychain || keychain::available().await {
        crate::persistence::secure_directory(&login.data_dir().join("credentials"))?;
        stores.push(Box::new(keychain::KeychainStore::for_provider(login)?));
    }
    Ok(stores)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn explicit_store_choice_and_invalid_override() {
        if cfg!(windows) {
            for value in [None, Some("file"), Some("keychain"), Some("other")] {
                assert_eq!(
                    choose_with_override(value).await.unwrap_err().to_string(),
                    require_supported().unwrap_err().to_string()
                );
            }
            return;
        }
        assert_eq!(
            choose_with_override(Some("file")).await.unwrap(),
            CredentialStoreKind::File
        );
        assert!(choose_with_override(Some("other")).await.is_err());
        if !cfg!(target_os = "linux") {
            assert!(choose_with_override(Some("keychain")).await.is_err());
        } else {
            assert_eq!(
                choose_with_override(Some("keychain")).await.unwrap(),
                CredentialStoreKind::Keychain
            );
        }
    }
}
