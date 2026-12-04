use super::{Credential, CredentialStore};
use crate::LoginError;
use code_config::LoginRef;
#[cfg(target_os = "linux")]
use std::time::Duration;

pub(super) struct KeychainStore {
    #[cfg(target_os = "linux")]
    account: String,
    #[cfg(target_os = "linux")]
    provider: String,
    #[cfg(target_os = "linux")]
    by_provider: bool,
    #[cfg(target_os = "linux")]
    data_dir: String,
    #[cfg(target_os = "linux")]
    generation: std::path::PathBuf,
    #[cfg(target_os = "linux")]
    label: String,
}
impl KeychainStore {
    pub(super) fn new(login: &LoginRef) -> Result<Self, LoginError> {
        let _ = login;
        Ok(Self {
            #[cfg(target_os = "linux")]
            provider: login.provider_id().into(),
            #[cfg(target_os = "linux")]
            by_provider: false,
            #[cfg(target_os = "linux")]
            account: format!("wsmp:{}:{}", login.provider_id(), login.origin()),
            #[cfg(target_os = "linux")]
            data_dir: std::fs::canonicalize(login.data_dir())
                .map_err(|_| unavailable())?
                .into_os_string()
                .into_string()
                .map_err(|_| unavailable())?,
            #[cfg(target_os = "linux")]
            generation: login
                .data_dir()
                .join("credentials")
                .join(format!("{}.gen", login.provider_id())),
            #[cfg(target_os = "linux")]
            label: format!("Cockpit Code wsmp login ({})", login.provider_id()),
        })
    }
    pub(super) fn for_provider(login: &LoginRef) -> Result<Self, LoginError> {
        Ok(Self {
            #[cfg(target_os = "linux")]
            by_provider: true,
            ..Self::new(login)?
        })
    }
    #[cfg(target_os = "linux")]
    fn search_attributes(&self) -> std::collections::HashMap<&str, &str> {
        let mut attrs = std::collections::HashMap::from([
            ("service", "cockpit-code"),
            ("dataDir", self.data_dir.as_str()),
        ]);
        if self.by_provider {
            attrs.insert("provider", &self.provider);
        } else {
            attrs.insert("account", &self.account);
        }
        attrs
    }
}
fn unavailable() -> LoginError {
    LoginError::Store("the keychain is locked or unavailable; unlock it, or log in again with COCKPIT_CODE_CREDENTIAL_STORE=file".into())
}
#[cfg(target_os = "linux")]
async fn connect() -> Result<secret_service::SecretService<'static>, LoginError> {
    secret_service::SecretService::connect(secret_service::EncryptionType::Dh)
        .await
        .map_err(|_| unavailable())
}
pub(super) async fn available() -> bool {
    #[cfg(target_os = "linux")]
    {
        tokio::time::timeout(Duration::from_secs(3), async {
            let service = connect().await?;
            let collection = service
                .get_default_collection()
                .await
                .map_err(|_| unavailable())?;
            if collection.is_locked().await.map_err(|_| unavailable())? {
                collection.unlock().await.map_err(|_| unavailable())?;
            }
            Ok::<_, LoginError>(())
        })
        .await
        .is_ok_and(|r| r.is_ok())
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}
#[async_trait::async_trait]
impl CredentialStore for KeychainStore {
    async fn load(&self) -> Result<Option<Credential>, LoginError> {
        Ok(self.load_all().await?.into_iter().next())
    }
    async fn load_all(&self) -> Result<Vec<Credential>, LoginError> {
        #[cfg(target_os = "linux")]
        {
            tokio::time::timeout(crate::owned::STORE_TIMEOUT, async {
                let service = connect().await?;
                let found = service
                    .search_items(self.search_attributes())
                    .await
                    .map_err(|_| unavailable())?;
                let mut credentials = Vec::new();
                for item in found.unlocked.iter().chain(found.locked.iter()) {
                    if item.is_locked().await.map_err(|_| unavailable())? {
                        item.unlock().await.map_err(|_| unavailable())?;
                    }
                    credentials.push(Credential::decode(
                        &item.get_secret().await.map_err(|_| unavailable())?,
                    )?);
                }
                Ok(credentials)
            })
            .await
            .map_err(|_| unavailable())?
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(unavailable())
        }
    }
    async fn save(&self, credential: &Credential) -> Result<(), LoginError> {
        #[cfg(target_os = "linux")]
        {
            super::generation::bump(&self.generation).await?;
            tokio::time::timeout(crate::owned::STORE_TIMEOUT, async {
                let service = connect().await?;
                let collection = service
                    .get_default_collection()
                    .await
                    .map_err(|_| unavailable())?;
                if collection.is_locked().await.map_err(|_| unavailable())? {
                    collection.unlock().await.map_err(|_| unavailable())?;
                }
                collection
                    .create_item(
                        &self.label,
                        std::collections::HashMap::from([
                            ("service", "cockpit-code"),
                            ("account", self.account.as_str()),
                            ("provider", self.provider.as_str()),
                            ("dataDir", self.data_dir.as_str()),
                        ]),
                        &credential.encode()?,
                        true,
                        "application/json",
                    )
                    .await
                    .map_err(|_| unavailable())?;
                Ok(())
            })
            .await
            .map_err(|_| unavailable())?
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = credential;
            Err(unavailable())
        }
    }
    async fn delete(&self) -> Result<(), LoginError> {
        #[cfg(target_os = "linux")]
        {
            super::generation::bump(&self.generation).await?;
            tokio::time::timeout(crate::owned::STORE_TIMEOUT, async {
                let service = connect().await?;
                let found = service
                    .search_items(self.search_attributes())
                    .await
                    .map_err(|_| unavailable())?;
                for item in found.unlocked.iter().chain(found.locked.iter()) {
                    if item.is_locked().await.map_err(|_| unavailable())? {
                        item.unlock().await.map_err(|_| unavailable())?;
                    }
                    item.delete().await.map_err(|_| unavailable())?;
                }
                Ok(())
            })
            .await
            .map_err(|_| unavailable())?
        }
        #[cfg(not(target_os = "linux"))]
        {
            Err(unavailable())
        }
    }
}
