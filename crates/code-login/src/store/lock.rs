use crate::{LoginError, TokenError};
use crate::{persistence::secure_directory, provider::validate_id};
use code_config::LoginRef;
#[cfg(unix)]
use std::os::{fd::AsRawFd, unix::fs::OpenOptionsExt};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock, Weak},
    time::Duration,
};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard};

pub(crate) struct ProviderLock {
    _process: OwnedMutexGuard<()>,
    _file: FileLock,
}
pub(crate) async fn lock(login: &LoginRef) -> Result<ProviderLock, TokenError> {
    // Both stages share one bound, including contention in this process.
    tokio::time::timeout(crate::owned::LOCK_TIMEOUT, async {
        let process = lock_provider(login).await?;
        let file = lock_file(login).await?;
        Ok(ProviderLock {
            _process: process,
            _file: file,
        })
    })
    .await
    .map_err(|_| unavailable())?
}

type LockMap = HashMap<(PathBuf, String), Weak<AsyncMutex<()>>>;
static LOCKS: OnceLock<Mutex<LockMap>> = OnceLock::new();
fn unavailable() -> TokenError {
    TokenError::Unavailable("credential is busy; wait a minute and try again".into())
}
async fn lock_provider(login: &LoginRef) -> Result<OwnedMutexGuard<()>, TokenError> {
    validate_id(login.provider_id()).map_err(|_| {
        TokenError::Store("invalid provider id; fix the provider configuration".into())
    })?;
    let mutex = {
        let mut locks = LOCKS
            .get_or_init(Mutex::default)
            .lock()
            .map_err(|_| unavailable())?;
        locks.retain(|_, weak| weak.strong_count() > 0);
        let key = (
            login.data_dir().to_path_buf(),
            login.provider_id().to_owned(),
        );
        if let Some(mutex) = locks.get(&key).and_then(Weak::upgrade) {
            mutex
        } else {
            let mutex = Arc::new(AsyncMutex::new(()));
            locks.insert(key, Arc::downgrade(&mutex));
            mutex
        }
    };
    tokio::time::timeout(crate::owned::LOCK_TIMEOUT, mutex.lock_owned())
        .await
        .map_err(|_| unavailable())
}
pub(crate) struct FileLock {
    _file: File,
}
pub(crate) async fn lock_file(login: &LoginRef) -> Result<FileLock, TokenError> {
    super::require_supported().map_err(|error| TokenError::Store(error.to_string()))?;
    validate_id(login.provider_id()).map_err(|_| {
        TokenError::Store("invalid provider id; fix the provider configuration".into())
    })?;
    let dir = login.data_dir().join("credentials");
    let path = dir.join(format!("{}.lock", login.provider_id()));
    let file = tokio::task::spawn_blocking(move || {
        secure_directory(&dir).map_err(store_error)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = options.open(path).map_err(|_| {
            TokenError::Store(
                "cannot open credential lock; check data directory permissions".into(),
            )
        })?;
        if !file.metadata().map_err(|_| unavailable())?.is_file() {
            return Err(TokenError::Store(
                "credential lock is not a file; fix data directory permissions".into(),
            ));
        }
        Ok::<_, TokenError>(file)
    })
    .await
    .map_err(|_| unavailable())??;
    acquire(file).await
}
/// Said by a test build when it finds the credential lock taken and waits for it.
#[cfg(test)]
pub(crate) const LOCK_BUSY: &str = "waiting for the credential lock";
async fn acquire(file: File) -> Result<FileLock, TokenError> {
    let deadline = tokio::time::Instant::now() + crate::owned::LOCK_TIMEOUT;
    #[cfg(test)]
    let mut said = false;
    loop {
        #[cfg(unix)]
        // SAFETY: the descriptor belongs to `file`, which stays alive in the guard.
        let acquired = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0;
        #[cfg(not(unix))]
        let acquired = file.try_lock().is_ok();
        if acquired {
            return Ok(FileLock { _file: file });
        }
        #[cfg(test)]
        if !std::mem::replace(&mut said, true) {
            eprintln!("{LOCK_BUSY}");
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(unavailable());
        }
        // Cancellation drops the descriptor immediately rather than leaving a
        // blocking thread holding up runtime shutdown while another process owns it.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn store_error(_: LoginError) -> TokenError {
    TokenError::Store("cannot prepare credential directory; check its permissions".into())
}
