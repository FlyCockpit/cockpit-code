//! ACP client `fs/read_text_file` and `fs/write_text_file` handler with a
//! retained root directory descriptor, symlink-safe `openat`/`mkdirat`, FIFO
//! rejection, size caps, cancellation propagation, and blocking I/O offloaded
//! from Tokio workers.

use crate::types::{HarnessError, RelayToken, Result};
#[cfg(windows)]
#[path = "client_fs/windows.rs"]
mod windows;

use async_trait::async_trait;
use code_engine::paths::Resolver;
#[cfg(unix)]
use sha2::{Digest, Sha256};
#[cfg(any(unix, test))]
use std::fs;
#[cfg(unix)]
use std::{
    collections::HashMap,
    io::Write,
    sync::{
        Mutex, OnceLock, Weak,
        atomic::{AtomicU64, Ordering},
    },
};
use std::{
    fs::File,
    io::Read,
    path::{Component, Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;

#[cfg(unix)]
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(1);

/// Process-global per-canonical-destination commit lock table shared across all
/// `ClientFsHandler` instances so concurrent sibling harnesses cannot validate
/// the same pre-write hash and silently overwrite one another.
#[cfg(unix)]
fn destination_commit_lock(canonical_path: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
    let table = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut map = table.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(existing) = map.get(canonical_path).and_then(Weak::upgrade) {
        return existing;
    }
    if map.len() >= 1024 {
        map.retain(|_, v| v.strong_count() > 0);
    }
    let lock = Arc::new(Mutex::new(()));
    map.insert(canonical_path.to_path_buf(), Arc::downgrade(&lock));
    lock
}

/// Maximum file size served or written through ACP client fs (4 MiB).
pub const MAX_CLIENT_FS_BYTES: usize = 4 * 1024 * 1024;

/// Access direction for an ACP client fs request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FsOperation {
    Read,
    Write,
}

/// Gate invoked before executing a client fs read or write.
/// For [`FsOperation::Write`], `before_bytes` carries the exact pre-write file
/// snapshot captured through the anchored root descriptor (or `None` if creating
/// a new file) and `write_content` carries the exact proposed UTF-8 content so
/// the gate computes diffs exclusively from the bound snapshot.
#[async_trait]
pub trait FsGate: Send + Sync {
    async fn authorize_fs(
        &self,
        op: FsOperation,
        resolved_path: &Path,
        before_bytes: Option<&[u8]>,
        write_content: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<()>;

    /// Execute the final blocking write publication step inside the engine's
    /// shared per-path commit barrier and journal write-scope revalidation.
    fn commit_fs_write(
        &self,
        _resolved_path: &Path,
        action: Box<dyn FnOnce() -> Result<()> + Send + '_>,
    ) -> Result<()> {
        action()
    }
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
    #[cfg(windows)]
    root_handle: Option<Arc<File>>,
    allow_read: bool,
    allow_write: bool,
    toolless: bool,
    gate: Arc<dyn FsGate>,
    secret: Option<RelayToken>,
}

impl ClientFsHandler {
    pub fn new(session_root: PathBuf, allow_write: bool, gate: Arc<dyn FsGate>) -> Self {
        #[cfg(unix)]
        let canonical_root = fs::canonicalize(&session_root).unwrap_or(session_root);
        #[cfg(windows)]
        let (canonical_root, root_handle) = match code_config::windows_path::resolve(&session_root)
        {
            Ok((root, true)) => {
                let handle = windows::open_root(&root).ok().map(Arc::new);
                (root, handle)
            }
            _ => (session_root, None),
        };
        #[cfg(unix)]
        let root_fd = open_root_dir_fd(&canonical_root);
        Self {
            session_root: canonical_root,
            #[cfg(unix)]
            root_fd,
            #[cfg(windows)]
            root_handle,
            allow_read: true,
            allow_write,
            toolless: false,
            gate,
            secret: None,
        }
    }

    pub fn with_read_text_file(mut self, allow: bool) -> Self {
        self.allow_read = allow;
        self
    }

    pub fn with_toolless(mut self, toolless: bool) -> Self {
        self.toolless = toolless;
        self
    }

    /// Attach the session's active relay bearer token so pre-existing files
    /// containing the token cannot leak into journaled write diffs.
    pub fn with_secret(mut self, secret: Option<RelayToken>) -> Self {
        self.secret = secret;
        self
    }

    pub fn allow_read(&self) -> bool {
        #[cfg(windows)]
        return self.allow_read && self.root_handle.is_some();
        #[cfg(not(windows))]
        self.allow_read
    }

    pub fn allow_write(&self) -> bool {
        cfg!(unix) && self.allow_write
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
        self.read_text_file_with_audit(raw_path, line, limit, cancel)
            .await
            .0
    }

    /// Variant of [`Self::read_text_file`] that also reports whether the request
    /// reached `FsGate::authorize_fs` (so callers can audit pre-gate refusals
    /// without duplicating engine-recorded permission history).
    pub(crate) async fn read_text_file_with_audit(
        &self,
        raw_path: &str,
        line: Option<usize>,
        limit: Option<usize>,
        cancel: &CancellationToken,
    ) -> (Result<String>, bool) {
        let mut reached_gate = false;
        let res = async {
            if cancel.is_cancelled() {
                return Err(HarnessError::Cancelled);
            }
            if !self.allow_read() {
                if self.toolless {
                    reached_gate = true;
                    let _ = self
                        .gate
                        .authorize_fs(FsOperation::Read, Path::new(raw_path), None, None, cancel)
                        .await;
                }
                return Err(HarnessError::PermissionDenied(
                    "fs/read_text_file is disabled for this harness".into(),
                ));
            }
            if let Some(secret_str) = self
                .secret
                .as_ref()
                .map(|t| t.expose())
                .filter(|s| !s.is_empty())
                && raw_path.contains(secret_str)
            {
                return Err(HarnessError::PermissionDenied(
                    "refused client fs request containing relay bearer token".into(),
                ));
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
            reached_gate = true;
            self.gate
                .authorize_fs(FsOperation::Read, &resolved, None, None, cancel)
                .await?;
            if cancel.is_cancelled() {
                return Err(HarnessError::Cancelled);
            }

            #[cfg(unix)]
            let root_fd = self.root_fd.clone().ok_or_else(|| {
                HarnessError::PathViolation("session root directory descriptor unavailable".into())
            })?;
            #[cfg(windows)]
            let root_handle = self.root_handle.clone().ok_or_else(|| {
                HarnessError::PathViolation("session root directory handle unavailable".into())
            })?;
            #[cfg(not(any(unix, windows)))]
            let root = self.session_root.clone();
            let cancel_bg = cancel.clone();

            tokio::task::spawn_blocking(move || {
                if cancel_bg.is_cancelled() {
                    return Err(HarnessError::Cancelled);
                }
                #[cfg(unix)]
                let file = open_readonly_from_root_fd(root_fd.0, &rel)?;
                #[cfg(windows)]
                let file = windows::open_readonly(&root_handle, &rel)?;
                #[cfg(not(any(unix, windows)))]
                let file = open_readonly_anchored_non_unix(&root, &rel)?;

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
        .await;
        (res, reached_gate)
    }

    /// Handle ACP `fs/write_text_file`. Refused immediately if `allow_write == false` (e.g. `agy`).
    pub async fn write_text_file(
        &self,
        raw_path: &str,
        content: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.write_text_file_with_audit(raw_path, content, cancel)
            .await
            .0
    }

    /// Variant of [`Self::write_text_file`] that also reports whether the request
    /// reached `FsGate::authorize_fs`.
    pub(crate) async fn write_text_file_with_audit(
        &self,
        raw_path: &str,
        content: &str,
        cancel: &CancellationToken,
    ) -> (Result<()>, bool) {
        let mut reached_gate = false;
        let res = async {
            if !self.allow_write {
                if self.toolless {
                    reached_gate = true;
                    let _ = self
                        .gate
                        .authorize_fs(
                            FsOperation::Write,
                            Path::new(raw_path),
                            None,
                            Some(content),
                            cancel,
                        )
                        .await;
                }
                return Err(HarnessError::PermissionDenied(
                    "fs/write_text_file is disabled for this harness".into(),
                ));
            }
            #[cfg(not(unix))]
            {
                let _ = (raw_path, content, cancel);
                return Err(HarnessError::PermissionDenied(
                    "fs/write_text_file requires Unix descriptor-anchored staging".into(),
                ));
            }
            #[cfg(unix)]
            {
                if cancel.is_cancelled() {
                    return Err(HarnessError::Cancelled);
                }
                if let Some(secret_str) = self
                    .secret
                    .as_ref()
                    .map(|t| t.expose())
                    .filter(|s| !s.is_empty())
                    && (raw_path.contains(secret_str) || content.contains(secret_str))
                {
                    return Err(HarnessError::PermissionDenied(
                        "refused client fs write containing relay bearer token".into(),
                    ));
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

                let root_fd = self.root_fd.clone().ok_or_else(|| {
                    HarnessError::PathViolation(
                        "session root directory descriptor unavailable".into(),
                    )
                })?;

                // Snapshot pre-write file bytes via the retained root descriptor so
                // authorization diffs and commit verification are bound to one snapshot.
                let rel_snap = rel.clone();
                let root_fd_snap = Arc::clone(&root_fd);
                let before_bytes: Option<Vec<u8>> = tokio::task::spawn_blocking(move || {
                    let opened = open_readonly_from_root_fd(root_fd_snap.0, &rel_snap);
                    match opened {
                        Ok(file) => {
                            let meta = file.metadata()?;
                            if !meta.is_file() {
                                return Err(HarnessError::PathViolation(
                                    "refusing to write non-regular file target".into(),
                                ));
                            }
                            if meta.len() > MAX_CLIENT_FS_BYTES as u64 {
                                return Err(HarnessError::PathViolation(format!(
                                    "existing target exceeds {MAX_CLIENT_FS_BYTES} byte client fs cap"
                                )));
                            }
                            let mut buf = Vec::new();
                            file.take(MAX_CLIENT_FS_BYTES as u64 + 1)
                                .read_to_end(&mut buf)?;
                            if buf.len() > MAX_CLIENT_FS_BYTES {
                                return Err(HarnessError::PathViolation(format!(
                                    "existing target exceeded {MAX_CLIENT_FS_BYTES} byte client fs cap"
                                )));
                            }
                            Ok(Some(buf))
                        }
                        Err(HarnessError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {
                            Ok(None)
                        }
                        Err(e) => Err(e),
                    }
                })
                .await
                .map_err(|_| HarnessError::Cancelled)??;

                let expected_hash = before_bytes.as_deref().map(sha256_bytes);

                // Fail closed if pre-existing file bytes contain the active relay bearer
                // token so the secret cannot leak into journaled diffs or approval prompts.
                if let Some(secret_bytes) = self
                    .secret
                    .as_ref()
                    .map(|t| t.expose().as_bytes())
                    .filter(|b| !b.is_empty())
                    && let Some(existing) = before_bytes.as_deref()
                    && existing
                        .windows(secret_bytes.len())
                        .any(|w| w == secret_bytes)
                {
                    return Err(HarnessError::PermissionDenied(
                        "refused client fs write on file containing relay bearer token".into(),
                    ));
                }

                if cancel.is_cancelled() {
                    return Err(HarnessError::Cancelled);
                }
                reached_gate = true;
                self.gate
                    .authorize_fs(
                        FsOperation::Write,
                        &resolved,
                        before_bytes.as_deref(),
                        Some(content),
                        cancel,
                    )
                    .await?;
                drop(before_bytes);
                if cancel.is_cancelled() {
                    return Err(HarnessError::Cancelled);
                }

                let commit_lock = destination_commit_lock(&resolved);
                let gate_for_commit = Arc::clone(&self.gate);
                let resolved_for_commit = resolved.clone();
                let data = content.as_bytes().to_vec();
                let cancel_bg = cancel.clone();

                tokio::task::spawn_blocking(move || {
                    // Hold destination-level lock AND execute inside `gate.commit_fs_write`
                    // (`tools::path_barrier` + `gate.commit_checked` journal write-scope recheck)
                    // so sibling harnesses and native agents serialize across validation & publish.
                    let _guard = commit_lock.lock().unwrap_or_else(|e| e.into_inner());
                    if cancel_bg.is_cancelled() {
                        return Err(HarnessError::Cancelled);
                    }
                    gate_for_commit.commit_fs_write(
                        &resolved_for_commit,
                        Box::new(move || {
                            if cancel_bg.is_cancelled() {
                                return Err(HarnessError::Cancelled);
                            }
                            commit_write_from_root_fd(
                                root_fd.0,
                                &rel,
                                expected_hash,
                                &data,
                                &cancel_bg,
                            )
                        }),
                    )
                })
                .await
                .map_err(|_| HarnessError::Cancelled)?
            }
        }
        .await;
        (res, reached_gate)
    }
}

fn resolve_contained_sync(session_root: &Path, raw_path: &str) -> Result<PathBuf> {
    if raw_path.is_empty() || raw_path.contains('\0') {
        return Err(HarnessError::PathViolation(
            "client fs path is empty or contains NUL".into(),
        ));
    }
    #[cfg(windows)]
    windows::validate_path(Path::new(raw_path))?;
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

#[cfg(unix)]
fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

#[cfg(unix)]
fn open_parent_dir_from_root_fd(
    root_fd: std::os::unix::io::RawFd,
    parents: &[String],
    create_parents: bool,
) -> Result<(Option<OwnedDirFd>, std::os::unix::io::RawFd)> {
    use std::{ffi::CString, os::unix::io::RawFd};

    let mut owned_step: Option<OwnedDirFd> = None;
    let mut current_fd: RawFd = root_fd;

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
        if create_parents && err.raw_os_error() == Some(libc::ENOENT) {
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
    Ok((owned_step, current_fd))
}

/// Walk path components relative to the already-opened, retained `root_fd`
/// using `openat(..., O_NOFOLLOW | O_DIRECTORY)` so replacing the root path
/// with a symlink after construction cannot bypass containment.
#[cfg(unix)]
fn open_readonly_from_root_fd(root_fd: std::os::unix::io::RawFd, parts: &[String]) -> Result<File> {
    use std::{ffi::CString, os::unix::io::FromRawFd};

    let (parents, leaf) = parts.split_at(parts.len() - 1);
    let (owned_step, current_fd) = open_parent_dir_from_root_fd(root_fd, parents, false)?;

    let leaf_c = CString::new(leaf[0].as_bytes())
        .map_err(|_| HarnessError::PathViolation("file name contains NUL".into()))?;
    let fd = unsafe {
        libc::openat(
            current_fd,
            leaf_c.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    let open_err = (fd < 0).then(std::io::Error::last_os_error);
    drop(owned_step);
    if let Some(err) = open_err {
        return Err(map_open_error(err));
    }
    // SAFETY: `fd` is a newly opened owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Commit an authorized write atomically inside `root_fd`:
/// - Stages the full payload into a newly created sibling temp file via
///   `openat(..., O_CREAT | O_EXCL | O_NOFOLLOW)` (never partial on disk,
///   never mutates outside hard links).
/// - For new files (`expected_hash == None`): links atomically via `linkat`
///   (failing with `EEXIST` if a file appeared concurrently), then unlinks temp.
/// - For existing files (`expected_hash == Some`): re-verifies the target's
///   SHA-256 through `openat(..., O_RDONLY | O_NOFOLLOW | O_NONBLOCK)` under
///   the serialized write lock, preserves permissions, rechecks cancellation,
///   and atomically swaps the directory entry via `renameat`.
#[cfg(unix)]
fn commit_write_from_root_fd(
    root_fd: std::os::unix::io::RawFd,
    parts: &[String],
    expected_hash: Option<[u8; 32]>,
    data: &[u8],
    cancel: &CancellationToken,
) -> Result<()> {
    use std::{
        ffi::CString,
        os::unix::io::{FromRawFd, RawFd},
    };

    let (parents, leaf) = parts.split_at(parts.len() - 1);
    let create_parents = expected_hash.is_none();
    let (_owned_parent, parent_fd) =
        open_parent_dir_from_root_fd(root_fd, parents, create_parents)?;
    let leaf_c = CString::new(leaf[0].as_bytes())
        .map_err(|_| HarnessError::PathViolation("file name contains NUL".into()))?;

    let existing_perms = if let Some(expected) = expected_hash {
        let existing_fd = unsafe {
            libc::openat(
                parent_fd,
                leaf_c.as_ptr(),
                libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            )
        };
        if existing_fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::ENOENT) {
                return Err(HarnessError::PathViolation(
                    "target file disappeared concurrently during write authorization".into(),
                ));
            }
            return Err(map_open_error(err));
        }
        // SAFETY: `existing_fd` is a newly opened owned descriptor.
        let existing = unsafe { File::from_raw_fd(existing_fd) };
        let meta = existing.metadata()?;
        if !meta.is_file() {
            return Err(HarnessError::PathViolation(
                "refusing to write non-regular file target".into(),
            ));
        }
        if meta.len() > MAX_CLIENT_FS_BYTES as u64 {
            return Err(HarnessError::PathViolation(
                "target file changed concurrently during write authorization".into(),
            ));
        }
        let mut current = Vec::new();
        existing
            .take(MAX_CLIENT_FS_BYTES as u64 + 1)
            .read_to_end(&mut current)?;
        if current.len() > MAX_CLIENT_FS_BYTES || sha256_bytes(&current) != expected {
            return Err(HarnessError::PathViolation(
                "target file changed concurrently during write authorization".into(),
            ));
        }
        Some(meta.permissions())
    } else {
        None
    };

    if cancel.is_cancelled() {
        return Err(HarnessError::Cancelled);
    }

    let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".cockpit-fs-tmp-{}-{seq}", std::process::id());
    let tmp_c = CString::new(tmp_name.as_bytes())
        .map_err(|_| HarnessError::PathViolation("invalid temp name".into()))?;
    let tmp_fd = unsafe {
        libc::openat(
            parent_fd,
            tmp_c.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644,
        )
    };
    if tmp_fd < 0 {
        return Err(map_open_error(std::io::Error::last_os_error()));
    }

    struct UnlinkTempGuard {
        parent_fd: RawFd,
        tmp_c: CString,
        armed: bool,
    }
    impl Drop for UnlinkTempGuard {
        fn drop(&mut self) {
            if self.armed {
                // SAFETY: `parent_fd` remains open for the duration of this scope.
                unsafe {
                    libc::unlinkat(self.parent_fd, self.tmp_c.as_ptr(), 0);
                }
            }
        }
    }
    let mut tmp_guard = UnlinkTempGuard {
        parent_fd,
        tmp_c: tmp_c.clone(),
        armed: true,
    };

    {
        // SAFETY: `tmp_fd` is a newly opened owned descriptor.
        let mut tmp_file = unsafe { File::from_raw_fd(tmp_fd) };
        if let Some(perms) = existing_perms {
            tmp_file.set_permissions(perms)?;
        }
        tmp_file.write_all(data)?;
        tmp_file.flush()?;
    }

    if cancel.is_cancelled() {
        return Err(HarnessError::Cancelled);
    }

    if expected_hash.is_none() {
        let rc = unsafe { libc::linkat(parent_fd, tmp_c.as_ptr(), parent_fd, leaf_c.as_ptr(), 0) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(libc::EEXIST) {
                return Err(HarnessError::PathViolation(
                    "target file appeared concurrently during write authorization".into(),
                ));
            }
            return Err(map_open_error(err));
        }
        // Leave `tmp_guard` armed so `tmp_c` is unlinked while `leaf_c` remains.
        return Ok(());
    }

    let rc = unsafe { libc::renameat(parent_fd, tmp_c.as_ptr(), parent_fd, leaf_c.as_ptr()) };
    if rc < 0 {
        return Err(map_open_error(std::io::Error::last_os_error()));
    }
    tmp_guard.armed = false;
    Ok(())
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

#[cfg(not(any(unix, windows)))]
fn open_readonly_anchored_non_unix(root: &Path, parts: &[String]) -> Result<File> {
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
    Ok(File::open(path)?)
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
            _before_bytes: Option<&[u8]>,
            _write_content: Option<&str>,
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
            _before_bytes: Option<&[u8]>,
            _write_content: Option<&str>,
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

        #[cfg(unix)]
        {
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
        }
        #[cfg(not(unix))]
        {
            assert!(!handler.allow_write());
            assert!(matches!(
                handler
                    .write_text_file("sub/new.txt", "created", &cancel)
                    .await,
                Err(HarnessError::PermissionDenied(_))
            ));
            assert!(!root.path().join("sub").exists());
        }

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

    #[cfg(unix)]
    #[tokio::test]
    async fn write_passes_content_to_gate_and_rejects_concurrent_modification() {
        use std::sync::Mutex;

        struct InspectAndMutateGate {
            seen_before: Mutex<Option<Vec<u8>>>,
            seen_content: Mutex<Option<String>>,
            tamper_path: Option<PathBuf>,
        }
        #[async_trait]
        impl FsGate for InspectAndMutateGate {
            async fn authorize_fs(
                &self,
                op: FsOperation,
                _path: &Path,
                before_bytes: Option<&[u8]>,
                write_content: Option<&str>,
                _cancel: &CancellationToken,
            ) -> Result<()> {
                if op == FsOperation::Write {
                    *self.seen_before.lock().unwrap() = before_bytes.map(|b| b.to_vec());
                    *self.seen_content.lock().unwrap() = write_content.map(ToOwned::to_owned);
                    if let Some(p) = &self.tamper_path {
                        fs::write(p, "concurrently-modified").unwrap();
                    }
                }
                Ok(())
            }
        }

        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("note.txt");
        let hardlink = root.path().join("hardlink.txt");
        fs::write(&target, "original").unwrap();
        fs::hard_link(&target, &hardlink).unwrap();

        let gate_ok = Arc::new(InspectAndMutateGate {
            seen_before: Mutex::new(None),
            seen_content: Mutex::new(None),
            tamper_path: None,
        });
        let handler_ok = ClientFsHandler::new(root.path().to_path_buf(), true, gate_ok.clone());
        let cancel = CancellationToken::new();
        handler_ok
            .write_text_file("note.txt", "proposed-v2", &cancel)
            .await
            .unwrap();
        assert_eq!(
            gate_ok.seen_before.lock().unwrap().as_deref(),
            Some(b"original".as_slice())
        );
        assert_eq!(
            gate_ok.seen_content.lock().unwrap().as_deref(),
            Some("proposed-v2")
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "proposed-v2");
        // Staged atomic replacement must NOT mutate pre-existing hard links.
        assert_eq!(fs::read_to_string(&hardlink).unwrap(), "original");

        // Concurrent change during authorization must fail closed without clobbering.
        let gate_tamper = Arc::new(InspectAndMutateGate {
            seen_before: Mutex::new(None),
            seen_content: Mutex::new(None),
            tamper_path: Some(target.clone()),
        });
        let handler_tamper = ClientFsHandler::new(root.path().to_path_buf(), true, gate_tamper);
        let err = handler_tamper
            .write_text_file("note.txt", "proposed-v3", &cancel)
            .await
            .unwrap_err();
        assert!(matches!(err, HarnessError::PathViolation(_)));
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "concurrently-modified"
        );
    }
}
