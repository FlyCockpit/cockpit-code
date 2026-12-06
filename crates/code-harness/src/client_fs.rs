//! ACP client `fs/read_text_file` and `fs/write_text_file` handler with a
//! retained root directory descriptor, symlink-safe `openat`/`mkdirat`, FIFO
//! rejection, size caps, cancellation propagation, and blocking I/O offloaded
//! from Tokio workers.

use crate::types::{HarnessError, Result};
use async_trait::async_trait;
use code_engine::paths::Resolver;
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

/// Maximum file size served or written through ACP client fs (4 MiB).
pub const MAX_CLIENT_FS_BYTES: usize = 4 * 1024 * 1024;

/// Access direction for an ACP client fs request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsOperation {
    Read,
    Write,
}

/// Gate invoked before executing a client fs read or write.
#[async_trait]
pub trait FsGate: Send + Sync {
    async fn authorize_fs(
        &self,
        op: FsOperation,
        resolved_path: &Path,
        cancel: &CancellationToken,
    ) -> Result<()>;
}

#[cfg(unix)]
struct OwnedDirFd(std::os::unix::io::RawFd);

#[cfg(unix)]
impl Drop for OwnedDirFd {
    fn drop(&mut self) {
        if self.0 >= 0 {
            // SAFETY: owned open directory descriptor.
            unsafe {
                libc::close(self.0);
            }
        }
    }
}

#[cfg(unix)]
fn open_root_dir_fd(root: &Path) -> Option<Arc<OwnedDirFd>> {
    use std::os::unix::ffi::OsStrExt;
    let root_c = std::ffi::CString::new(root.as_os_str().as_bytes()).ok()?;
    // SAFETY: valid C string passed to open(2); O_DIRECTORY ensures root is a dir.
    let fd = unsafe {
        libc::open(
            root_c.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    (fd >= 0).then(|| Arc::new(OwnedDirFd(fd)))
}

/// Enforces strict root-descriptor-anchored path containment and permission
/// checks for ACP `fs/*`.
pub struct ClientFsHandler {
    session_root: PathBuf,
    #[cfg(unix)]
    root_fd: Option<Arc<OwnedDirFd>>,
    allow_write: bool,
    gate: Arc<dyn FsGate>,
}

impl ClientFsHandler {
    pub fn new(session_root: PathBuf, allow_write: bool, gate: Arc<dyn FsGate>) -> Self {
        let canonical_root = fs::canonicalize(&session_root).unwrap_or(session_root);
        #[cfg(unix)]
        let root_fd = open_root_dir_fd(&canonical_root);
        Self {
            session_root: canonical_root,
            #[cfg(unix)]
            root_fd,
            allow_write,
            gate,
        }
    }

    pub fn allow_write(&self) -> bool {
        self.allow_write
    }

    /// Resolve `raw_path` literally (no `~`, `file://`, or suffix salvage) and
    /// return its path inside `session_root`, failing closed on any escape or NUL byte.
    pub fn resolve_contained(&self, raw_path: &str) -> Result<PathBuf> {
        resolve_contained_sync(&self.session_root, raw_path)
    }

    /// Handle ACP `fs/read_text_file`.
    pub async fn read_text_file(
        &self,
        raw_path: &str,
        line: Option<usize>,
        limit: Option<usize>,
        cancel: &CancellationToken,
    ) -> Result<String> {
        if cancel.is_cancelled() {
            return Err(HarnessError::Cancelled);
        }
        let root_for_resolve = self.session_root.clone();
        let raw_owned = raw_path.to_owned();
        let (resolved, rel) = tokio::task::spawn_blocking(move || {
            let resolved = resolve_contained_sync(&root_for_resolve, &raw_owned)?;
            let rel = relative_components(&root_for_resolve, &resolved)?;
            Ok::<_, HarnessError>((resolved, rel))
        })
        .await
        .map_err(|_| HarnessError::Cancelled)??;

        if cancel.is_cancelled() {
            return Err(HarnessError::Cancelled);
        }
        self.gate
            .authorize_fs(FsOperation::Read, &resolved, cancel)
            .await?;
        if cancel.is_cancelled() {
            return Err(HarnessError::Cancelled);
        }

        #[cfg(unix)]
        let root_fd = self.root_fd.clone().ok_or_else(|| {
            HarnessError::PathViolation("session root directory descriptor unavailable".into())
        })?;
        #[cfg(not(unix))]
        let root = self.session_root.clone();
        let cancel_bg = cancel.clone();

        tokio::task::spawn_blocking(move || {
            if cancel_bg.is_cancelled() {
                return Err(HarnessError::Cancelled);
            }
            #[cfg(unix)]
            let file = open_regular_from_root_fd(root_fd.0, &rel, false)?;
            #[cfg(not(unix))]
            let file = open_regular_anchored_non_unix(&root, &rel, false)?;

            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(HarnessError::PathViolation(
                    "requested path is not a regular file".into(),
                ));
            }
            if meta.len() > MAX_CLIENT_FS_BYTES as u64 {
                return Err(HarnessError::PathViolation(format!(
                    "file exceeds {MAX_CLIENT_FS_BYTES} byte client fs cap"
                )));
            }
            let mut buf = Vec::new();
            file.take(MAX_CLIENT_FS_BYTES as u64 + 1)
                .read_to_end(&mut buf)?;
            if buf.len() > MAX_CLIENT_FS_BYTES {
                return Err(HarnessError::PathViolation(format!(
                    "file exceeded {MAX_CLIENT_FS_BYTES} byte client fs cap while reading"
                )));
            }
            let content = String::from_utf8(buf).map_err(|_| {
                HarnessError::PathViolation("requested file is not valid UTF-8".into())
            })?;
            Ok(slice_lines(&content, line, limit))
        })
        .await
        .map_err(|_| HarnessError::Cancelled)?
    }

    /// Handle ACP `fs/write_text_file`. Refused immediately if `allow_write == false` (e.g. `agy`).
    pub async fn write_text_file(
        &self,
        raw_path: &str,
        content: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if !self.allow_write {
            return Err(HarnessError::PermissionDenied(
                "fs/write_text_file is disabled for this harness".into(),
            ));
        }
        if cancel.is_cancelled() {
            return Err(HarnessError::Cancelled);
        }
        if content.len() > MAX_CLIENT_FS_BYTES {
            return Err(HarnessError::PathViolation(format!(
                "write content exceeds {MAX_CLIENT_FS_BYTES} byte client fs cap"
            )));
        }
        let root_for_resolve = self.session_root.clone();
        let raw_owned = raw_path.to_owned();
        let (resolved, rel) = tokio::task::spawn_blocking(move || {
            let resolved = resolve_contained_sync(&root_for_resolve, &raw_owned)?;
            let rel = relative_components(&root_for_resolve, &resolved)?;
            Ok::<_, HarnessError>((resolved, rel))
        })
        .await
        .map_err(|_| HarnessError::Cancelled)??;

        if cancel.is_cancelled() {
            return Err(HarnessError::Cancelled);
        }
        self.gate
            .authorize_fs(FsOperation::Write, &resolved, cancel)
            .await?;
        if cancel.is_cancelled() {
            return Err(HarnessError::Cancelled);
        }

        #[cfg(unix)]
        let root_fd = self.root_fd.clone().ok_or_else(|| {
            HarnessError::PathViolation("session root directory descriptor unavailable".into())
        })?;
        #[cfg(not(unix))]
        let root = self.session_root.clone();
        let data = content.as_bytes().to_vec();
        let cancel_bg = cancel.clone();

        tokio::task::spawn_blocking(move || {
            if cancel_bg.is_cancelled() {
                return Err(HarnessError::Cancelled);
            }
            #[cfg(unix)]
            let mut file = open_regular_from_root_fd(root_fd.0, &rel, true)?;
            #[cfg(not(unix))]
            let mut file = open_regular_anchored_non_unix(&root, &rel, true)?;

            let meta = file.metadata()?;
            if !meta.is_file() {
                return Err(HarnessError::PathViolation(
                    "refusing to write non-regular file target".into(),
                ));
            }
            file.set_len(0)?;
            file.write_all(&data)?;
            file.flush()?;
            Ok(())
        })
        .await
        .map_err(|_| HarnessError::Cancelled)?
    }
}

fn resolve_contained_sync(session_root: &Path, raw_path: &str) -> Result<PathBuf> {
    if raw_path.is_empty() || raw_path.contains('\0') {
        return Err(HarnessError::PathViolation(
            "client fs path is empty or contains NUL".into(),
        ));
    }
    let resolver = Resolver::new(session_root.to_path_buf());
    let resolved = resolver
        .resolve_literal(raw_path)
        .map_err(|e| HarnessError::PathViolation(format!("failed to resolve path: {e}")))?;
    if !resolved.starts_with(session_root) {
        return Err(HarnessError::PathViolation(format!(
            "path '{raw_path}' escapes session root"
        )));
    }
    Ok(resolved)
}

fn relative_components(root: &Path, resolved: &Path) -> Result<Vec<String>> {
    let rel = resolved
        .strip_prefix(root)
        .map_err(|_| HarnessError::PathViolation("resolved path is outside session root".into()))?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => {
                let text = s
                    .to_str()
                    .ok_or_else(|| HarnessError::PathViolation("non-UTF-8 path segment".into()))?;
                if text.is_empty() || text.contains('\0') {
                    return Err(HarnessError::PathViolation("invalid path segment".into()));
                }
                parts.push(text.to_owned());
            }
            Component::CurDir => {}
            _ => {
                return Err(HarnessError::PathViolation(
                    "unexpected non-relative path component".into(),
                ));
            }
        }
    }
    if parts.is_empty() {
        return Err(HarnessError::PathViolation(
            "path names session root directory itself".into(),
        ));
    }
    Ok(parts)
}

/// Walk path components relative to the already-opened, retained `root_fd`
/// using `openat(..., O_NOFOLLOW | O_DIRECTORY)` so replacing the root path
/// with a symlink after construction cannot bypass containment.
#[cfg(unix)]
fn open_regular_from_root_fd(
    root_fd: std::os::unix::io::RawFd,
    parts: &[String],
    write: bool,
) -> Result<File> {
    use std::{
        ffi::CString,
        os::unix::io::{FromRawFd, RawFd},
    };

    let mut owned_step: Option<OwnedDirFd> = None;
    let mut current_fd: RawFd = root_fd;

    let (parents, leaf) = parts.split_at(parts.len() - 1);
    for seg in parents {
        let seg_c = CString::new(seg.as_bytes())
            .map_err(|_| HarnessError::PathViolation("path segment contains NUL".into()))?;
        let next = unsafe {
            libc::openat(
                current_fd,
                seg_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if next >= 0 {
            owned_step = Some(OwnedDirFd(next));
            current_fd = next;
            continue;
        }
        let err = std::io::Error::last_os_error();
        if write && err.raw_os_error() == Some(libc::ENOENT) {
            let mk = unsafe { libc::mkdirat(current_fd, seg_c.as_ptr(), 0o755) };
            if mk < 0 {
                let mk_err = std::io::Error::last_os_error();
                if mk_err.raw_os_error() != Some(libc::EEXIST) {
                    return Err(HarnessError::Io(mk_err));
                }
            }
            let opened = unsafe {
                libc::openat(
                    current_fd,
                    seg_c.as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                )
            };
            if opened < 0 {
                return Err(map_open_error(std::io::Error::last_os_error()));
            }
            owned_step = Some(OwnedDirFd(opened));
            current_fd = opened;
        } else {
            return Err(map_open_error(err));
        }
    }

    let leaf_c = CString::new(leaf[0].as_bytes())
        .map_err(|_| HarnessError::PathViolation("file name contains NUL".into()))?;
    let flags = if write {
        libc::O_WRONLY | libc::O_CREAT | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC
    } else {
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC
    };
    let fd = unsafe { libc::openat(current_fd, leaf_c.as_ptr(), flags, 0o644) };
    let open_err = (fd < 0).then(std::io::Error::last_os_error);
    drop(owned_step);
    if let Some(err) = open_err {
        return Err(map_open_error(err));
    }
    // SAFETY: `fd` is a newly opened owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

#[cfg(unix)]
fn map_open_error(err: std::io::Error) -> HarnessError {
    match err.raw_os_error() {
        Some(libc::ELOOP | libc::ENOTDIR) => {
            HarnessError::PathViolation("refusing symlink or non-directory component".into())
        }
        Some(libc::ENXIO) => {
            HarnessError::PathViolation("refusing non-regular file (FIFO/device)".into())
        }
        _ => HarnessError::Io(err),
    }
}

#[cfg(not(unix))]
fn open_regular_anchored_non_unix(root: &Path, parts: &[String], write: bool) -> Result<File> {
    let mut path = root.to_path_buf();
    for part in parts {
        path.push(part);
        if let Ok(meta) = fs::symlink_metadata(&path)
            && meta.file_type().is_symlink()
        {
            return Err(HarnessError::PathViolation(
                "refusing symlink path component".into(),
            ));
        }
    }
    if write {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        Ok(fs::OpenOptions::new().write(true).create(true).open(path)?)
    } else {
        Ok(File::open(path)?)
    }
}

fn slice_lines(content: &str, line: Option<usize>, limit: Option<usize>) -> String {
    if line.is_none() && limit.is_none() {
        return content.to_owned();
    }
    let start = line.unwrap_or(1).saturating_sub(1);
    let lines = content.lines().skip(start);
    let selected: Vec<&str> = match limit {
        Some(n) => lines.take(n).collect(),
        None => lines.collect(),
    };
    selected.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct AllowAllGate(AtomicUsize);
    #[async_trait]
    impl FsGate for AllowAllGate {
        async fn authorize_fs(
            &self,
            _op: FsOperation,
            _path: &Path,
            _cancel: &CancellationToken,
        ) -> Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct DenyAllGate;
    #[async_trait]
    impl FsGate for DenyAllGate {
        async fn authorize_fs(
            &self,
            op: FsOperation,
            _path: &Path,
            _cancel: &CancellationToken,
        ) -> Result<()> {
            Err(HarnessError::PermissionDenied(format!("denied {op:?}")))
        }
    }

    #[tokio::test]
    async fn read_and_write_enforce_containment_symlinks_fifos_and_write_disable() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(root.path().join("hello.txt"), "line1\nline2\nline3\n").unwrap();
        fs::write(outside.path().join("secret.txt"), "top-secret").unwrap();

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                outside.path().join("secret.txt"),
                root.path().join("escape_link"),
            )
            .unwrap();
            let fifo =
                std::ffi::CString::new(root.path().join("myfifo").to_string_lossy().as_bytes())
                    .unwrap();
            assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        }

        let cancel = CancellationToken::new();
        let gate = Arc::new(AllowAllGate(AtomicUsize::new(0)));
        let handler = ClientFsHandler::new(root.path().to_path_buf(), true, gate.clone());

        let text = handler
            .read_text_file("hello.txt", Some(2), Some(1), &cancel)
            .await
            .unwrap();
        assert_eq!(text, "line2");
        assert_eq!(gate.0.load(Ordering::SeqCst), 1);

        // Traversal and unrooted absolute paths fail closed (no suffix salvage!).
        assert!(
            handler
                .read_text_file("../outside.txt", None, None, &cancel)
                .await
                .is_err()
        );
        assert!(
            handler
                .read_text_file("/etc/hello.txt", None, None, &cancel)
                .await
                .is_err()
        );
        #[cfg(unix)]
        {
            assert!(
                handler
                    .read_text_file("escape_link", None, None, &cancel)
                    .await
                    .is_err()
            );
            assert!(
                handler
                    .write_text_file("myfifo", "data", &cancel)
                    .await
                    .is_err()
            );
            assert!(
                handler
                    .read_text_file("myfifo", None, None, &cancel)
                    .await
                    .is_err()
            );
        }

        // Write works when allowed.
        handler
            .write_text_file("sub/new.txt", "created", &cancel)
            .await
            .unwrap();
        assert_eq!(
            fs::read_to_string(root.path().join("sub/new.txt")).unwrap(),
            "created"
        );

        // Cancelled write aborts cleanly before writing.
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert!(matches!(
            handler.write_text_file("never.txt", "x", &cancelled).await,
            Err(HarnessError::Cancelled)
        ));
        assert!(!root.path().join("never.txt").exists());

        // Write disabled (e.g., agy) refuses writes cleanly.
        let no_write = ClientFsHandler::new(root.path().to_path_buf(), false, gate);
        assert!(matches!(
            no_write.write_text_file("a.txt", "x", &cancel).await,
            Err(HarnessError::PermissionDenied(_))
        ));

        // Gate denial blocks reads.
        let denied = ClientFsHandler::new(root.path().to_path_buf(), true, Arc::new(DenyAllGate));
        assert!(matches!(
            denied
                .read_text_file("hello.txt", None, None, &cancel)
                .await,
            Err(HarnessError::PermissionDenied(_))
        ));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn non_utf8_root_dir_is_opened_without_lossy_utf8_fallback() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let base = tempfile::tempdir().unwrap();
        let raw_dir = base.path().join(OsStr::from_bytes(b"ws_\xff"));
        let replacement_dir = base.path().join("ws_\u{FFFD}");
        fs::create_dir(&raw_dir).unwrap();
        fs::create_dir(&replacement_dir).unwrap();
        fs::write(raw_dir.join("target.txt"), "real").unwrap();
        fs::write(replacement_dir.join("target.txt"), "wrong").unwrap();

        let handler =
            ClientFsHandler::new(raw_dir, false, Arc::new(AllowAllGate(AtomicUsize::new(0))));
        let cancel = CancellationToken::new();
        let text = handler
            .read_text_file("target.txt", None, None, &cancel)
            .await
            .unwrap();
        assert_eq!(text, "real");
    }
}
