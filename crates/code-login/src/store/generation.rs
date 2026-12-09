use crate::{LoginError, persistence};
use code_config::LoginRef;
use std::path::{Path, PathBuf};

// Invalidate before mutation; readers that miss the cache take the provider lock.
pub(super) async fn bump(path: &Path) -> Result<(), LoginError> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || write(&path))
        .await
        .map_err(|_| failure())?
}
fn write(path: &Path) -> Result<(), LoginError> {
    persistence::secure_directory(path.parent().ok_or_else(failure)?)?;
    let mut generation = [0u8; 32];
    getrandom::fill(&mut generation).map_err(|_| failure())?;
    persistence::atomic_write(path, &generation)
}
fn path(login: &LoginRef) -> PathBuf {
    login
        .data_dir()
        .join("credentials")
        .join(format!("{}.gen", login.provider_id()))
}
pub(crate) async fn read(login: &LoginRef) -> Option<Vec<u8>> {
    super::require_supported().ok()?;
    tokio::fs::read(path(login))
        .await
        .ok()
        .filter(|bytes| bytes.len() == 32)
}
fn failure() -> LoginError {
    LoginError::Store(
        "cannot update credential generation; check data directory permissions".into(),
    )
}
