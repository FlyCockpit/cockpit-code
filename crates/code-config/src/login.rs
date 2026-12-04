//! A provider's `auth` block: the provider's bearer token comes from a login
//! (`cockpit-code login wsmp`), not from the config. The block holds no
//! secret, only where the credential lives.
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// `"auth": {"type": "wsmp", "origin": "https://…", "store": "keychain"}`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProviderAuth {
    #[serde(rename = "type")]
    pub kind: AuthKind,
    /// The instance origin the user confirmed (`https://host[:port]`).
    pub origin: String,
    /// Where the credential is stored.
    pub store: CredentialStoreKind,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AuthKind {
    Wsmp,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum CredentialStoreKind {
    /// Secret Service on Linux; other systems use the file store.
    Keychain,
    /// `<data>/credentials/<provider-id>.json`, mode 0600.
    File,
}

/// A provider's login, resolved when the config loads: the provider id and
/// data directory locate the credential; `auth` says which store holds it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoginRef {
    provider_id: String,
    data_dir: PathBuf,
    auth: ProviderAuth,
}

impl LoginRef {
    pub fn new(
        provider_id: impl Into<String>,
        data_dir: impl Into<PathBuf>,
        auth: ProviderAuth,
    ) -> Self {
        Self {
            provider_id: provider_id.into(),
            data_dir: data_dir.into(),
            auth,
        }
    }
    pub fn provider_id(&self) -> &str {
        &self.provider_id
    }
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }
    pub fn origin(&self) -> &str {
        &self.auth.origin
    }
    pub fn store(&self) -> CredentialStoreKind {
        self.auth.store
    }
    pub fn kind(&self) -> AuthKind {
        self.auth.kind
    }
}

// Use the same URL normalization as runtime credential validation.
fn http_origin(value: &str) -> Option<String> {
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) || value.contains('\\') {
        return None;
    }
    let url = url::Url::parse(value).ok()?;
    let authority = value.split_once("://")?.1.split(['/', '?', '#']).next()?;
    if !matches!(url.scheme(), "http" | "https")
        || authority.contains('@')
        || !url.username().is_empty()
        || url.password().is_some()
        || url.host_str().is_none()
    {
        return None;
    }
    if url.scheme() == "http"
        && !matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

pub(crate) fn validate_kind(has_auth: bool, command: bool) -> Result<(), String> {
    if has_auth && command {
        return Err("auth requires an HTTP provider type".into());
    }
    Ok(())
}

pub(crate) fn validate_headers(has_auth: bool, authorization: bool) -> Result<(), String> {
    if has_auth && authorization {
        return Err("auth: remove the Authorization header: the wsmp login supplies it".into());
    }
    Ok(())
}

pub(crate) fn validate_origin(
    auth: Option<&ProviderAuth>,
    url: Option<&str>,
) -> Result<(), String> {
    if let Some(auth) = auth {
        let origin = http_origin(&auth.origin).filter(|origin| *origin == auth.origin);
        if origin.is_none()
            || auth.origin.contains(['?', '#'])
            || auth
                .origin
                .split_once("://")
                .is_none_or(|(_, rest)| rest.contains('/'))
            || url.and_then(http_origin) != origin
        {
            return Err("baseUrl must be on exactly auth.origin (scheme, host and port)".into());
        }
    }

    Ok(())
}
