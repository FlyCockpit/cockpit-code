use super::{Credential, CredentialStore, failure};
use crate::LoginError;
use crate::persistence::{atomic_write, secure_directory, sync_directory};
#[cfg(unix)]
use std::{
    fs,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
};
use std::{fs::OpenOptions, io::Read, path::PathBuf};

pub(super) struct FileStore {
    path: PathBuf,
}
impl FileStore {
    pub(super) fn new(path: PathBuf) -> Self {
        Self { path }
    }
}
#[async_trait::async_trait]
impl CredentialStore for FileStore {
    async fn load(&self) -> Result<Option<Credential>, LoginError> {
        super::require_supported()?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            if let Some(parent) = path.parent().filter(|p| p.exists()) {
                secure_directory(parent)?;
            }
            if std::fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(failure());
            }
            let mut options = OpenOptions::new();
            options.read(true);
            #[cfg(unix)]
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            let file = match options.open(&path) {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(_) => return Err(failure()),
            };
            if !file.metadata().map_err(|_| failure())?.is_file() {
                return Err(failure());
            }
            #[cfg(unix)]
            file.set_permissions(fs::Permissions::from_mode(0o600))
                .map_err(|_| failure())?;
            let mut bytes = Vec::new();
            file.take(1024 * 1024 + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| failure())?;
            if bytes.len() > 1024 * 1024 {
                return Err(failure());
            }
            let credential = Credential::decode(&bytes)?;
            // Another process may have published this file before its save
            // failed to sync the rename. Establish durability before use here.
            sync_directory(path.parent().ok_or_else(failure)?)?;
            Ok(Some(credential))
        })
        .await
        .map_err(|_| failure())?
    }
    async fn save(&self, credential: &Credential) -> Result<(), LoginError> {
        super::require_supported()?;
        super::generation::bump(&self.path.with_extension("gen")).await?;
        let bytes = credential.encode()?;
        let path = self.path.clone();
        tokio::task::spawn_blocking(move || {
            secure_directory(path.parent().ok_or_else(failure)?)?;
            atomic_write(&path, &bytes)
        })
        .await
        .map_err(|_| failure())?
    }
    async fn delete(&self) -> Result<(), LoginError> {
        super::require_supported()?;
        super::generation::bump(&self.path.with_extension("gen")).await?;
        match tokio::fs::remove_file(&self.path).await {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(failure()),
        }
    }
}
#[cfg(test)]
mod tests {
    #[cfg(not(windows))]
    use super::*;
    #[cfg(unix)]
    #[tokio::test]
    async fn file_modes_atomic_replace_and_symlink_refusal() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("credentials");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o777)).unwrap();
        secure_directory(&dir).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        let path = dir.join("wsmp.json");
        atomic_write(&path, b"old").unwrap();
        atomic_write(&path, b"new").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"new");
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let symlink = dir.join("link.json");
        std::os::unix::fs::symlink(&path, &symlink).unwrap();
        assert!(FileStore::new(symlink.clone()).load().await.is_err());
        assert!(atomic_write(&symlink, b"no").is_err());
    }
    #[tokio::test]
    #[cfg(not(windows))]
    async fn missing_credential_does_not_require_a_directory_sync() {
        let tmp = tempfile::tempdir().unwrap();
        let _failure = crate::persistence::DirectorySyncFailure::after(tmp.path(), 0);
        assert!(
            FileStore::new(tmp.path().join("missing.json"))
                .load()
                .await
                .unwrap()
                .is_none()
        );
    }
    #[test]
    fn provider_id_validation() {
        for id in ["../secret", "", "/tmp/p", ".foo", "a/b", &"x".repeat(65)] {
            assert!(crate::provider::validate_id(id).is_err());
        }
        for id in ["wsmp", "A_0.b-c", &"a".repeat(64)] {
            assert!(crate::provider::validate_id(id).is_ok());
        }
    }
}
