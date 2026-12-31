use crate::{Instance, LoginError, LoginUi, Question, contract::ModelList, http, persistence};
use code_config::{AuthKind, CredentialStoreKind, LoginRef, ProviderAuth};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub(crate) mod server_models;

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
    #[cfg(windows)]
    if is_dos_device(id) {
        return Err(LoginError::Store(
            "provider id is a reserved Windows device name. Choose another provider id".into(),
        ));
    }
    Ok(())
}
#[cfg(windows)]
fn is_dos_device(id: &str) -> bool {
    let stem = id
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || matches!(
            stem.as_bytes(),
            [b'C', b'O', b'M', b'1'..=b'9'] | [b'L', b'P', b'T', b'1'..=b'9']
        )
}
pub(crate) fn path(config: &Path, id: &str) -> Result<PathBuf, LoginError> {
    validate_id(id).map_err(|error| LoginError::Config(error.to_string()))?;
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
    let bytes = read_path(&path).await.map_err(|_| fail())?;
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
    match read_path(&path(config, id)?).await {
        Ok(bytes) => Ok(Some(Sha256::digest(bytes).into())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(LoginError::Config(
            "cannot read provider file; check config directory permissions".into(),
        )),
    }
}
async fn read_path(path: &Path) -> std::io::Result<Vec<u8>> {
    #[cfg(not(windows))]
    return tokio::fs::read(path).await;
    #[cfg(windows)]
    {
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || persistence::windows::read_plain_file(&path)).await?
    }
}
pub(crate) fn open_snapshot(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(not(windows))]
    return std::fs::File::open(path);
    #[cfg(windows)]
    persistence::windows::open_plain_file(path, std::fs::OpenOptions::new().read(true))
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
    data: &Path,
    id: &str,
    instance: &Instance,
    kind: CredentialStoreKind,
    models: BTreeMap<String, Value>,
    expected: Option<[u8; 32]>,
) -> Result<Vec<String>, LoginError> {
    let path = path(config, id)?;
    let (previous_server, previous_bytes) = server_models::read_server_models(data, id).await;
    let existing_value: Option<Value> = match read_path(&path).await {
        // Another kind of provider brings settings (such as an `Authorization`
        // header) that don't go with a login: the login replaces it whole.
        Ok(bytes) => serde_json::from_slice(&bytes)
            .ok()
            .filter(|value: &Value| value["auth"]["type"] == "wsmp"),
        Err(_) => None,
    };
    let existing_models = server_models::models_map(existing_value.as_ref());
    let merged = server_models::merge_models(&existing_models, &previous_server, &models);
    let record = server_models::record(&previous_server, &models, &merged);
    server_models::store_server_models(data, id, &record).await?;
    let host = url::Url::parse(instance.origin().as_str())
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_default();
    let names = merged.keys().cloned().collect();
    let auth = ProviderAuth {
        kind: AuthKind::Wsmp,
        origin: instance.origin().to_string(),
        store: kind,
    };
    let mut value = existing_value.unwrap_or_else(|| serde_json::json!({}));
    let object = value.as_object_mut().unwrap();
    object.insert("baseUrl".into(), instance.model_api().into());
    object.insert("auth".into(), serde_json::to_value(&auth).unwrap());
    object.insert("models".into(), serde_json::to_value(&merged).unwrap());
    if object.get("type").is_none() {
        object.insert("type".into(), "openai-chat".into());
    }
    if object.get("label").is_none() {
        object.insert("label".into(), format!("wsmp ({host})").into());
    }
    let bytes = serde_json::to_vec_pretty(&value)
        .map_err(|_| LoginError::Config("could not encode the provider; run login again".into()))?;
    let published = tokio::task::spawn_blocking(move || {
        let parent = path
            .parent()
            .ok_or_else(|| LoginError::Config("invalid config directory; check its path".into()))?;
        std::fs::create_dir_all(parent).map_err(|_| {
            LoginError::Config("cannot create providers directory; check config permissions".into())
        })?;
        let fail = || LoginError::Config("cannot write provider file; check config permissions or run login again if another login changed it".into());
        if let Some(expected) = expected {
            persistence::atomic_publish(&path, &bytes, |temp, path| {
                #[cfg(not(windows))]
                let current = std::fs::read(path).map_err(|_| fail())?;
                #[cfg(windows)]
                let current = persistence::windows::read_plain_file(path).map_err(|_| fail())?;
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
    .map_err(|_| LoginError::Config("provider write interrupted; run login again".into()))?;
    match published {
        Ok(()) => Ok(names),
        Err(error) => {
            server_models::restore_server_models(data, id, previous_bytes.as_deref()).await;
            Err(error)
        }
    }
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
        #[cfg(not(windows))]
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
    #[cfg(not(windows))]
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
            #[cfg(not(windows))]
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
        #[cfg(not(windows))]
        let create_failure = LockFailure::Create;
        #[cfg(windows)]
        let create_failure = |_| LockFailure::Other(LoginError::Config(
            "could not open a safe provider lock on Windows. Check config permissions and use a regular directory and lock file without reparse points".into(),
        ));
        std::fs::create_dir_all(lock.parent().ok_or_else(|| LockFailure::Other(fail()))?)
            .map_err(create_failure)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        #[cfg(windows)]
        return persistence::windows::open_lock(&lock, &mut options).map_err(create_failure);
        #[cfg(not(windows))]
        {
            let file = options.open(lock).map_err(create_failure)?;
            if !file
                .metadata()
                .map_err(|_| LockFailure::Other(fail()))?
                .is_file()
            {
                return Err(LockFailure::Other(fail()));
            }
            Ok(file)
        }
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
        #[cfg(not(any(unix, windows)))]
        let acquired = file.try_lock().is_ok();
        #[cfg(windows)]
        let acquired = match file.try_lock() {
            Ok(()) => true,
            Err(std::fs::TryLockError::WouldBlock) => false,
            Err(std::fs::TryLockError::Error(_)) => {
                return Err(LockFailure::Other(LoginError::Config(
                    "cannot lock the provider file. Check config permissions and filesystem support".into(),
                )));
            }
        };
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
    #[cfg(not(windows))]
    let (Ok(old), Ok(current)) = (original.metadata(), std::fs::metadata(path)) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        old.dev() == current.dev() && old.ino() == current.ino()
    }
    #[cfg(windows)]
    {
        let Ok(current) = open_snapshot(path) else {
            return false;
        };
        let (Ok(original), Ok(current)) = (
            persistence::windows::file_id(original),
            persistence::windows::file_id(&current),
        ) else {
            return false;
        };
        original == current
    }
    #[cfg(not(any(unix, windows)))]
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
    #[cfg(windows)]
    #[test]
    fn provider_ids_cannot_name_windows_devices() {
        for id in ["CoN", "nul.json", "COM1", "lpt9.backup"] {
            assert!(validate_id(id).is_err());
        }
        for id in ["console", "com10", "wsmp.nul"] {
            assert!(validate_id(id).is_ok());
        }
    }
    #[cfg(windows)]
    #[test]
    fn snapshot_identity_survives_a_rename_and_distinguishes_replacement() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("wsmp.json");
        let renamed = temp.path().join("old.json");
        std::fs::write(&path, b"same bytes").unwrap();
        let snapshot = open_snapshot(&path).unwrap();
        assert!(same_file(&snapshot, &path));
        std::fs::rename(&path, &renamed).unwrap();
        assert!(same_file(&snapshot, &renamed));
        assert!(!same_file(&snapshot, &path));
        std::fs::write(&path, b"same bytes").unwrap();
        assert!(!same_file(&snapshot, &path));
    }
    #[cfg(windows)]
    #[tokio::test]
    async fn invalid_lock_path_does_not_allow_unlocked_logout() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("providers/.wsmp.lock")).unwrap();
        let error = logout_lock(temp.path(), "wsmp").await.unwrap_err();
        assert!(error.to_string().contains("safe provider lock on Windows"));
    }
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
    #[cfg(not(windows))]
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
