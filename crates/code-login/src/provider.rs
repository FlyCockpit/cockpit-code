use crate::{Instance, LoginError, LoginUi, Question, contract::ModelList, http, persistence};
use code_config::{AuthKind, CredentialStoreKind, LoginRef, ProviderAuth};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub(crate) fn validate_id(id: &str) -> Result<(), LoginError> {
    if id.is_empty()
        || id.len() > 64
        || !id.as_bytes()[0].is_ascii_alphanumeric()
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(LoginError::Store("invalid provider id; use 1–64 letters, digits, dots, underscores or hyphens, starting with a letter or digit".into()));
    }
    Ok(())
}
pub(crate) fn path(config: &Path, id: &str) -> Result<PathBuf, LoginError> {
    validate_id(id).map_err(|_| LoginError::Config("invalid provider id; use 1–64 letters, digits, dots, underscores or hyphens, starting with a letter or digit".into()))?;
    Ok(config.join("providers").join(format!("{id}.json")))
}
pub(crate) async fn read_login(
    config: &Path,
    data: &Path,
    id: &str,
) -> Result<LoginRef, LoginError> {
    let path = path(config, id)?;
    let fail = || {
        LoginError::Config(format!(
            "{} must contain a wsmp auth block; check the provider id",
            path.display()
        ))
    };
    let bytes = tokio::fs::read(&path).await.map_err(|_| fail())?;
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| fail())?;
    let auth: ProviderAuth =
        serde_json::from_value(value.get("auth").cloned().ok_or_else(fail)?).map_err(|_| fail())?;
    let origin = crate::parse_instance(&auth.origin).map_err(|_| fail())?;
    if origin.as_str() != auth.origin {
        return Err(fail());
    }
    Ok(LoginRef::new(id, data, auth))
}
pub(crate) async fn choose_id(
    config: &Path,
    data: &Path,
    requested: Option<String>,
    instance: &Instance,
    ui: &dyn LoginUi,
) -> Result<(String, Option<[u8; 32]>), LoginError> {
    let mut id = requested.clone().unwrap_or_else(|| "wsmp".into());
    let default = path(config, &id)?;
    if requested.is_none()
        && tokio::fs::try_exists(&default).await.map_err(|_| {
            LoginError::Config(
                "cannot check provider files; check config directory permissions".into(),
            )
        })?
    {
        let same = read_login(config, data, &id)
            .await
            .is_ok_and(|login| login.origin() == instance.origin().as_str());
        if !same {
            let url = url::Url::parse(instance.origin().as_str()).map_err(|_| {
                LoginError::Config("invalid instance host; specify --provider-id".into())
            })?;
            let host: String = url
                .host_str()
                .unwrap_or("instance")
                .chars()
                .map(|c| {
                    if c.is_ascii_lowercase() || c.is_ascii_digit() {
                        c
                    } else {
                        '-'
                    }
                })
                .collect();
            id = format!("wsmp-{}", host.chars().take(59).collect::<String>());
        }
    }
    let revision = revision(config, &id).await?;
    if revision.is_some() && !ui.ask(Question::ReplaceProvider { id: id.clone() }).await {
        return Err(LoginError::Cancelled);
    }
    Ok((id, revision))
}
pub(crate) async fn revision(config: &Path, id: &str) -> Result<Option<[u8; 32]>, LoginError> {
    match tokio::fs::read(path(config, id)?).await {
        Ok(bytes) => Ok(Some(Sha256::digest(bytes).into())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(LoginError::Config(
            "cannot read provider file; check config directory permissions".into(),
        )),
    }
}
pub(crate) async fn models(
    request: reqwest::RequestBuilder,
) -> Result<BTreeMap<String, Value>, LoginError> {
    let reply = http::send(request).await?;
    if !reply.success() {
        return Err(LoginError::Protocol(
            "could not list models; check model access in the wsmp dashboard and run login again"
                .into(),
        ));
    }
    Ok(reply
        .json::<ModelList>()?
        .models()
        .into_iter()
        .map(|m| m.into_config())
        .collect())
}
pub(crate) async fn write(
    config: &Path,
    id: &str,
    instance: &Instance,
    kind: CredentialStoreKind,
    models: BTreeMap<String, Value>,
    expected: Option<[u8; 32]>,
) -> Result<Vec<String>, LoginError> {
    let path = path(config, id)?;
    let host = url::Url::parse(instance.origin().as_str())
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    let names = models.keys().cloned().collect();
    let auth = ProviderAuth {
        kind: AuthKind::Wsmp,
        origin: instance.origin().to_string(),
        store: kind,
    };
    let value = serde_json::json!({"type":"openai-chat", "label":format!("wsmp ({host})"), "baseUrl":instance.model_api(), "auth":auth, "models":models});
    let bytes = serde_json::to_vec_pretty(&value)
        .map_err(|_| LoginError::Config("could not encode the provider; run login again".into()))?;
    tokio::task::spawn_blocking(move || {
        let parent = path
            .parent()
            .ok_or_else(|| LoginError::Config("invalid config directory; check its path".into()))?;
        std::fs::create_dir_all(parent).map_err(|_| {
            LoginError::Config("cannot create providers directory; check config permissions".into())
        })?;
        let fail = || LoginError::Config("cannot write provider file; check config permissions or run login again if another login changed it".into());
        if let Some(expected) = expected {
            persistence::atomic_publish(&path, &bytes, |temp, path| {
                let current = std::fs::read(path).map_err(|_| fail())?;
                if <[u8; 32]>::from(Sha256::digest(current)) != expected {
                    return Err(LoginError::Config("provider changed; run login again".into()));
                }
                std::fs::rename(temp, path).map_err(|_| fail())
            }).map_err(|_| fail())
        } else {
            persistence::atomic_create(&path, &bytes).map_err(|_| fail())
        }
    })
    .await
    .map_err(|_| LoginError::Config("provider write interrupted; run login again".into()))??;
    Ok(names)
}

/// Configuration locks precede credential locks. The lock inode is never
/// removed, so sessions sharing config but using different data dirs serialize.
pub(crate) async fn lock(config: &Path, id: &str) -> Result<std::fs::File, LoginError> {
    lock_inner(config, id, crate::owned::LOCK_TIMEOUT)
        .await
        .map_err(LockFailure::into_login)
}

pub(crate) async fn logout_lock(
    config: &Path,
    id: &str,
) -> Result<Option<std::fs::File>, LoginError> {
    logout_lock_result(lock_inner(config, id, crate::owned::LOCK_TIMEOUT).await)
}
fn logout_lock_result(
    result: Result<std::fs::File, LockFailure>,
) -> Result<Option<std::fs::File>, LoginError> {
    match result {
        Ok(file) => Ok(Some(file)),
        Err(LockFailure::Create(error))
            if error.raw_os_error().is_some_and(|code| {
                [libc::EROFS, libc::EACCES, libc::EPERM, libc::ELOOP].contains(&code)
            }) =>
        {
            Ok(None)
        }
        Err(error) => Err(error.into_login()),
    }
}

enum LockFailure {
    Create(std::io::Error),
    Busy,
    Other(LoginError),
}
impl LockFailure {
    fn into_login(self) -> LoginError {
        match self {
            LockFailure::Busy => LoginError::Config(
                "provider lock busy (timeout); wait a minute and try logout or login again".into(),
            ),
            LockFailure::Create(_) => LoginError::Config(
                "could not create the provider lock; check config permissions and try again".into(),
            ),
            LockFailure::Other(error) => error,
        }
    }
}
async fn lock_inner(
    config: &Path,
    id: &str,
    timeout: std::time::Duration,
) -> Result<std::fs::File, LockFailure> {
    let provider = path(config, id).map_err(LockFailure::Other)?;
    let lock = provider.with_file_name(format!(".{id}.lock"));
    let file = tokio::task::spawn_blocking(move || {
        #[cfg(unix)]
        use std::os::unix::fs::OpenOptionsExt;
        let fail = || {
            LoginError::Config(
                "provider is busy or unavailable; check config permissions and try again".into(),
            )
        };
        std::fs::create_dir_all(lock.parent().ok_or_else(|| LockFailure::Other(fail()))?)
            .map_err(LockFailure::Create)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        let file = options.open(lock).map_err(LockFailure::Create)?;
        if !file
            .metadata()
            .map_err(|_| LockFailure::Other(fail()))?
            .is_file()
        {
            return Err(LockFailure::Other(fail()));
        }
        Ok(file)
    })
    .await
    .map_err(|_| {
        LockFailure::Other(LoginError::Config(
            "provider lock interrupted; run login again".into(),
        ))
    })??;
    let start = tokio::time::Instant::now();
    #[cfg(test)]
    let mut reported = false;
    loop {
        #[cfg(unix)]
        // SAFETY: the file descriptor remains open in the returned guard.
        let acquired = {
            use std::os::fd::AsRawFd;
            (unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) }) == 0
        };
        #[cfg(not(unix))]
        let acquired = file.try_lock().is_ok();
        if acquired {
            return Ok(file);
        }
        #[cfg(test)]
        if !reported {
            if let Some(waiter) = LOCK_WAITERS.lock().unwrap().get(&provider) {
                let _ = waiter.send(());
            }
            reported = true;
        }
        if start.elapsed() >= timeout {
            return Err(LockFailure::Busy);
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

pub(crate) fn same_file(original: &std::fs::File, path: &Path) -> bool {
    let (Ok(old), Ok(current)) = (original.metadata(), std::fs::metadata(path)) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        old.dev() == current.dev() && old.ino() == current.ino()
    }
    #[cfg(not(unix))]
    {
        // Non-Unix releases are unsupported; conservatively retain config.
        let _ = (old, current);
        false
    }
}

#[cfg(test)]
static LOCK_WAITERS: std::sync::Mutex<BTreeMap<PathBuf, tokio::sync::mpsc::UnboundedSender<()>>> =
    std::sync::Mutex::new(BTreeMap::new());
#[cfg(test)]
pub(crate) struct LockWaiter {
    path: PathBuf,
    receiver: tokio::sync::mpsc::UnboundedReceiver<()>,
}
#[cfg(test)]
impl LockWaiter {
    pub(crate) fn observe(config: &Path, id: &str) -> Self {
        let path = path(config, id).unwrap();
        let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
        assert!(
            LOCK_WAITERS
                .lock()
                .unwrap()
                .insert(path.clone(), sender)
                .is_none()
        );
        Self { path, receiver }
    }
    pub(crate) async fn blocked(&mut self) {
        tokio::time::timeout(std::time::Duration::from_secs(10), self.receiver.recv())
            .await
            .expect("provider never attempted the held lock")
            .unwrap();
    }
}
#[cfg(test)]
impl Drop for LockWaiter {
    fn drop(&mut self) {
        LOCK_WAITERS.lock().unwrap().remove(&self.path);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn logout_lock_timeout_is_busy_and_never_falls_back_to_unlocked_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let _guard = lock(temp.path(), "wsmp").await.unwrap();
        let result =
            logout_lock_result(lock_inner(temp.path(), "wsmp", std::time::Duration::ZERO).await);
        assert!(
            matches!(result, Err(LoginError::Config(message)) if message.contains("provider lock busy (timeout)"))
        );
    }
    #[test]
    fn logout_lock_falls_back_only_for_permission_or_read_only_errors() {
        for code in [libc::EROFS, libc::EACCES, libc::EPERM, libc::ELOOP] {
            assert!(matches!(
                logout_lock_result(Err(LockFailure::Create(std::io::Error::from_raw_os_error(
                    code
                )))),
                Ok(None)
            ));
        }
        assert!(
            logout_lock_result(Err(LockFailure::Create(std::io::Error::from_raw_os_error(
                libc::EIO
            ))))
            .is_err()
        );
    }
}
