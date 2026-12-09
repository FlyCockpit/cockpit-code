use crate::LoginError;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};
#[cfg(windows)]
pub(crate) mod windows;

fn failure() -> LoginError {
    LoginError::Store("cannot persist the file; check directory permissions and try again".into())
}

pub(crate) fn require_secure_storage() -> Result<(), LoginError> {
    if cfg!(windows) {
        // The file store relies on owner-only permissions and durable directory
        // updates. Inherited Windows ACLs and a file flush cannot establish both.
        return Err(LoginError::Store(
            "wsmp credential storage is unavailable on Windows until private, durable storage is supported. Use a supported system or manage grants in the wsmp dashboard".into(),
        ));
    }
    Ok(())
}

pub(crate) fn secure_directory(path: &Path) -> Result<(), LoginError> {
    require_secure_storage()?;
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path).map_err(|_| failure())?;
    let metadata = fs::symlink_metadata(path).map_err(|_| failure())?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        return Err(failure());
    }
    #[cfg(unix)]
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).map_err(|_| failure())?;
    Ok(())
}
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), LoginError> {
    require_secure_storage()?;
    write_file(
        path,
        bytes,
        |temp, path| fs::rename(temp, path).map_err(|_| failure()),
        sync_directory,
        true,
    )
}
pub(crate) fn atomic_create(path: &Path, bytes: &[u8]) -> Result<(), LoginError> {
    atomic_create_with(path, bytes, |source, target| fs::hard_link(source, target))
}
fn atomic_create_with(
    path: &Path,
    bytes: &[u8],
    link: impl FnOnce(&Path, &Path) -> std::io::Result<()>,
) -> Result<(), LoginError> {
    atomic_publish(path, bytes, |temp, path| match link(temp, path) {
        Ok(()) => Ok(()),
        #[cfg(not(windows))]
        Err(error)
            if error.kind() == std::io::ErrorKind::Unsupported
                || error.raw_os_error().is_some_and(|code| {
                    [libc::EPERM, libc::EXDEV, libc::EOPNOTSUPP, libc::ENOTSUP].contains(&code)
                }) =>
        {
            // Publishers hold the config lock. Readers see only the completed
            // temporary file after rename, including on filesystems without links.
            match fs::symlink_metadata(path) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                _ => return Err(create_failure()),
            }
            fs::rename(temp, path).map_err(|_| create_failure())
        }
        Err(_) => Err(create_failure()),
    })
}
fn create_failure() -> LoginError {
    LoginError::Config("provider already exists or cannot be created; run login again to approve replacement and check config permissions".into())
}
#[cfg(test)]
static FSYNC_FAILURES: std::sync::Mutex<std::collections::BTreeMap<std::path::PathBuf, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());
#[cfg(test)]
pub(crate) struct DirectorySyncFailure(std::path::PathBuf);
#[cfg(test)]
impl DirectorySyncFailure {
    pub(crate) fn after(parent: &Path, successful_syncs: usize) -> Self {
        assert!(
            FSYNC_FAILURES
                .lock()
                .unwrap()
                .insert(parent.to_owned(), successful_syncs)
                .is_none()
        );
        Self(parent.to_owned())
    }
}
#[cfg(test)]
impl Drop for DirectorySyncFailure {
    fn drop(&mut self) {
        FSYNC_FAILURES.lock().unwrap().remove(&self.0);
    }
}
pub(crate) fn sync_directory(parent: &Path) -> Result<(), LoginError> {
    #[cfg(test)]
    if let Some(remaining) = FSYNC_FAILURES.lock().unwrap().get_mut(parent) {
        if *remaining == 0 {
            return Err(failure());
        }
        *remaining -= 1;
    }
    #[cfg(not(windows))]
    {
        let directory = fs::File::open(parent).map_err(|_| failure())?;
        directory_sync_result(directory.sync_all())
    }
    #[cfg(windows)]
    {
        let directory = windows::open_directory(parent).map_err(|_| failure())?;
        directory.sync_all().map_err(|_| failure())
    }
}
#[cfg(not(windows))]
fn directory_sync_result(result: std::io::Result<()>) -> Result<(), LoginError> {
    match result {
        Ok(()) => Ok(()),
        Err(error)
            if error.raw_os_error().is_some_and(|code| {
                [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP].contains(&code)
            }) =>
        {
            Ok(())
        }
        Err(_) => Err(failure()),
    }
}
pub(crate) fn atomic_publish(
    path: &Path,
    bytes: &[u8],
    publish: impl FnOnce(&Path, &Path) -> Result<(), LoginError>,
) -> Result<(), LoginError> {
    write_file(path, bytes, publish, sync_directory, false)
}
fn write_file(
    path: &Path,
    bytes: &[u8],
    publish: impl FnOnce(&Path, &Path) -> Result<(), LoginError>,
    sync: impl FnOnce(&Path) -> Result<(), LoginError>,
    durable: bool,
) -> Result<(), LoginError> {
    let parent = path.parent().ok_or_else(failure)?;
    #[cfg(windows)]
    let _directory = windows::open_directory(parent).map_err(|_| failure())?;
    #[cfg(windows)]
    match fs::symlink_metadata(path) {
        Ok(meta) if windows::is_plain_file(&meta) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        _ => return Err(failure()),
    }
    #[cfg(not(windows))]
    if let Ok(meta) = fs::symlink_metadata(path)
        && (meta.file_type().is_symlink() || !meta.is_file())
    {
        return Err(failure());
    }
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|_| failure())?;
    let temp = parent.join(format!(
        ".credential-{:032x}.tmp",
        u128::from_ne_bytes(nonce)
    ));
    let write = || -> Result<(), LoginError> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut file = options.open(&temp).map_err(|_| failure())?;
        file.write_all(bytes).map_err(|_| failure())?;
        file.sync_all().map_err(|_| failure())?;
        publish(&temp, path)?;
        // Credentials must be durable before their provider is published.
        // Provider publication itself is committed even if its directory sync fails.
        let synced = sync(parent);
        if durable {
            synced?;
        }
        Ok(())
    };
    let result = write();
    let _ = fs::remove_file(temp);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(windows)]
    #[test]
    fn credential_writes_and_directory_creation_fail_closed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("credentials");
        let path = dir.join("wsmp.json");
        let expected = require_secure_storage().unwrap_err().to_string();
        assert_eq!(secure_directory(&dir).unwrap_err().to_string(), expected);
        assert_eq!(
            atomic_write(&path, b"unused").unwrap_err().to_string(),
            expected
        );
        assert!(!dir.exists());
        fs::create_dir(&dir).unwrap();
        fs::write(&path, b"existing").unwrap();
        assert!(atomic_write(&path, b"unused").is_err());
        assert_eq!(fs::read(path).unwrap(), b"existing");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }
    #[test]
    #[cfg(not(windows))]
    fn unsupported_directory_sync_is_allowed_but_io_failure_is_not() {
        for code in [libc::EINVAL, libc::ENOTSUP, libc::EOPNOTSUPP] {
            assert!(directory_sync_result(Err(std::io::Error::from_raw_os_error(code))).is_ok());
        }
        assert!(directory_sync_result(Err(std::io::Error::from_raw_os_error(libc::EIO))).is_err());
    }
    #[test]
    fn published_file_survives_directory_sync_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("provider.json");
        write_file(
            &path,
            b"published",
            |temp, path| fs::rename(temp, path).map_err(|_| failure()),
            |_| Err(failure()),
            false,
        )
        .unwrap();
        assert_eq!(fs::read(path).unwrap(), b"published");
    }
    #[test]
    #[cfg(not(windows))]
    fn credential_directory_sync_failure_is_reported_after_rename() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("credential.json");
        let _failure = DirectorySyncFailure::after(tmp.path(), 0);
        let result = atomic_write(&path, b"credential");
        assert!(result.is_err());
        assert_eq!(fs::read(path).unwrap(), b"credential");
    }
    #[test]
    #[cfg(not(windows))]
    fn unsupported_hard_links_publish_completed_file_by_rename() {
        for code in [libc::ENOTSUP, libc::EOPNOTSUPP, libc::EPERM, libc::EXDEV] {
            let tmp = tempfile::tempdir().unwrap();
            let path = tmp.path().join("provider.json");
            atomic_create_with(&path, b"first", |temp, target| {
                assert!(!target.exists());
                assert_eq!(fs::read(temp).unwrap(), b"first");
                Err(std::io::Error::from_raw_os_error(code))
            })
            .unwrap();
            assert_eq!(fs::read(&path).unwrap(), b"first");
            assert!(
                atomic_create_with(&path, b"second", |_, _| Err(
                    std::io::Error::from_raw_os_error(code)
                ))
                .is_err()
            );
            assert_eq!(fs::read(&path).unwrap(), b"first");
            assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        }
    }

    #[test]
    fn eexist_never_uses_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("provider.json");
        assert!(
            atomic_create_with(&path, b"unexpected", |_, _| Err(std::io::Error::from(
                std::io::ErrorKind::AlreadyExists
            )))
            .is_err()
        );
        assert!(!path.exists());
    }

    #[cfg(windows)]
    #[test]
    fn unsupported_hard_links_do_not_publish_provider() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("provider.json");
        assert!(
            atomic_create_with(&path, b"unpublished", |_, _| Err(std::io::Error::from(
                std::io::ErrorKind::Unsupported
            )))
            .is_err()
        );
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
    }
    #[test]
    fn atomic_create_never_replaces_existing_provider() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("provider.json");
        atomic_create(&path, b"first").unwrap();
        assert!(atomic_create(&path, b"second").is_err());
        assert_eq!(fs::read(path).unwrap(), b"first");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }
}
