//! One private directory per session, deleted when the session closes.
//!
//! A live session holds a shared lock on its directory; only who gets the
//! exclusive lock may delete it, so a crashed session's directory goes at a
//! later start and a live one stays.
use super::owned;
use sha2::{Digest, Sha256};
use std::{
    ffi::CString,
    fs::{self, File},
    io,
    os::{
        fd::AsRawFd,
        unix::{
            ffi::OsStrExt,
            fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
        },
    },
    path::{Path, PathBuf},
    sync::Mutex,
    time::Duration,
};

pub(super) struct Scratch {
    /// Symlinks resolved: the scratch directories of all sessions.
    base: PathBuf,
    path: PathBuf,
    state: Mutex<State>,
}
#[derive(Default)]
struct State {
    held: Option<File>,
    closed: bool,
}
impl Scratch {
    pub(super) fn new(cache: &Path, session: &str) -> Self {
        Self::with_short_root(cache, session, Some(Path::new("/tmp")))
    }
    pub(super) fn with_short_root(cache: &Path, session: &str, short_root: Option<&Path>) -> Self {
        let base = choose_base(cache, short_root);
        let scratch = Self {
            path: base.join(short_session(session)),
            base,
            state: Mutex::default(),
        };
        // Left by a crash, or of a session claimed from a live process: kept.
        if scratch.path.exists() {
            let _ = scratch.create();
        }
        let stale = scratch.base.clone();
        // Deleting what a crashed session left can take long.
        std::thread::spawn(move || sweep(&stale));
        scratch
    }
    pub(super) fn path(&self) -> &Path {
        &self.path
    }
    pub(super) fn base(&self) -> &Path {
        &self.base
    }
    pub(super) fn belongs_to_another(&self, path: &Path) -> bool {
        path.starts_with(&self.base) && !path.starts_with(&self.path)
    }
    pub(super) fn create(&self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if state.closed {
            return Err(io::Error::other("the session is closed"));
        }
        if state.held.as_ref().is_some_and(|f| names(&self.path, f)) {
            return Ok(());
        }
        state.held = None;
        if !owned::create_anchored(&self.base)?
            || !owned::private(&fs::symlink_metadata(&self.base)?)
        {
            return Err(io::Error::other("the scratch directory is not private"));
        }
        for _ in 0..50 {
            make_private(&self.path)?;
            let dir = match open_dir(&self.path) {
                Ok(dir) => dir,
                // Deleted as stale meanwhile.
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if dir.metadata()?.uid() != owned::euid() {
                return Err(io::Error::other("the scratch directory is not private"));
            }
            if lock(&dir, libc::LOCK_SH) && names(&self.path, &dir) {
                dir.set_permissions(fs::Permissions::from_mode(0o700))?;
                state.held = Some(dir);
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Err(io::Error::other("the scratch directory is being deleted"))
    }
    pub(super) fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        if state.held.take().is_some() {
            // A child being started holds its copy of the lock until it execs.
            for _ in 0..10 {
                if delete_unused(&self.path) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

fn cache_base(cache: &Path) -> PathBuf {
    super::resolve(cache).join("scratch")
}
/// Short per-user root under `short_root` (typically `/tmp/cc-<uid>` or
/// `/private/tmp/cc-<uid>` on macOS) so Unix-domain sockets inside `$TMPDIR`
/// stay well below `UNIX_PATH_MAX`. Falls back to `<cache>/scratch` if the
/// short root fails ownership, anchor, or writability checks.
fn choose_base(cache: &Path, short_root: Option<&Path>) -> PathBuf {
    if let Some(root) = short_root {
        let resolved = super::resolve(root);
        let candidate = resolved.join(format!("cc-{}", owned::euid()));
        if short_base_usable(&resolved, &candidate) {
            return candidate;
        }
    }
    cache_base(cache)
}
fn short_base_usable(parent: &Path, candidate: &Path) -> bool {
    if !owned::anchored(candidate) {
        return false;
    }
    match fs::symlink_metadata(candidate) {
        Ok(meta) => owned::private(&meta) && dir_writable(candidate),
        Err(e) if e.kind() == io::ErrorKind::NotFound => dir_writable(parent),
        Err(_) => false,
    }
}
fn dir_writable(dir: &Path) -> bool {
    let Ok(cpath) = CString::new(dir.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `cpath` is a valid NUL-terminated path for the duration of the call.
    unsafe { libc::access(cpath.as_ptr(), libc::W_OK | libc::X_OK) == 0 }
}
/// Deterministic 16-hex-char directory name per session so claimed sessions
/// resolve the same path while keeping `$TMPDIR` short.
fn short_session(session: &str) -> String {
    let digest = Sha256::digest(session.as_bytes());
    crate::hex::hex(&digest[..8])
}
fn make_private(dir: &Path) -> io::Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => Err(e),
        _ => Ok(()),
    }
}
fn open_dir(path: &Path) -> io::Result<File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}
fn lock(dir: &File, kind: i32) -> bool {
    // SAFETY: the descriptor is open for the duration of the call.
    unsafe { libc::flock(dir.as_raw_fd(), kind | libc::LOCK_NB) == 0 }
}
/// Whether `path` still is the opened directory.
fn names(path: &Path, dir: &File) -> bool {
    let (Ok(there), Ok(here)) = (fs::symlink_metadata(path), dir.metadata()) else {
        return false;
    };
    (there.dev(), there.ino()) == (here.dev(), here.ino())
}
/// False while a session uses the directory. Nothing in it is followed.
fn delete_unused(path: &Path) -> bool {
    let Ok(dir) = open_dir(path) else {
        return true;
    };
    if !lock(&dir, libc::LOCK_EX) {
        return false;
    }
    if names(path, &dir) {
        let _ = fs::remove_dir_all(path);
    }
    true
}
/// Deletes the directories of sessions that crashed.
fn sweep(base: &Path) {
    if !fs::symlink_metadata(base).is_ok_and(|meta| owned::private(&meta)) || !owned::anchored(base)
    {
        return;
    }
    for entry in fs::read_dir(base).into_iter().flatten().flatten() {
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            delete_unused(&entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    /// Whatever the umask, nobody else can replace anything in it.
    fn private_temp() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o700)).unwrap();
        temp
    }

    #[test]
    fn is_private_made_on_demand_and_deleted_on_close() {
        let temp = private_temp();
        let scratch = Scratch::with_short_root(temp.path(), "session", None);
        assert!(!scratch.path().exists());
        scratch.create().unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().mode() & 0o777;
        assert_eq!(mode(scratch.path()), 0o700);
        assert_eq!(mode(&scratch.base), 0o700);
        // Gone (the agent may delete it), it comes back.
        fs::remove_dir(scratch.path()).unwrap();
        scratch.create().unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("kept"), "").unwrap();
        symlink(&outside, scratch.path().join("link")).unwrap();
        scratch.close();
        assert!(!scratch.path().exists());
        assert!(outside.join("kept").exists());
        assert!(scratch.create().is_err());
    }

    #[test]
    fn only_unused_directories_are_swept_and_no_symlink_is_followed() {
        let temp = private_temp();
        let live = Scratch::with_short_root(temp.path(), "live", None);
        live.create().unwrap();
        fs::write(live.path().join("kept"), "").unwrap();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("kept"), "").unwrap();
        // Built aside and moved in whole: the sweep that `new` started may run at any time.
        let staging = temp.path().join("staging");
        fs::create_dir(&staging).unwrap();
        symlink(&outside, staging.join("link")).unwrap();
        let stale = live.base.join("stale");
        fs::rename(&staging, &stale).unwrap();
        symlink(&outside, live.base.join("linked")).unwrap();
        // A sweep that a new session started may be deleting it already.
        for _ in 0..100 {
            sweep(&live.base);
            if !stale.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!stale.exists());
        assert!(live.path().join("kept").exists());
        assert!(outside.join("kept").exists());
        // A second holder (a claimed session) keeps it from the first's close.
        let claimed = Scratch::with_short_root(temp.path(), "live", None);
        live.close();
        assert!(claimed.path().join("kept").exists());
        claimed.close();
        assert!(!claimed.path().exists());
    }

    #[test]
    fn a_planted_symlink_or_shared_base_is_not_used() {
        let temp = private_temp();
        let outside = temp.path().join("outside");
        fs::create_dir(&outside).unwrap();
        // Shared before any session exists, so no sweep ever finds it safe.
        let stale = cache_base(temp.path()).join("stale");
        fs::create_dir_all(&stale).unwrap();
        fs::set_permissions(stale.parent().unwrap(), fs::Permissions::from_mode(0o777)).unwrap();
        let scratch = Scratch::with_short_root(temp.path(), "session", None);
        sweep(&scratch.base);
        assert!(stale.exists());
        assert!(scratch.create().is_err());
        // Private now, so a sweep may delete what is in it.
        fs::set_permissions(&scratch.base, fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&outside, scratch.path()).unwrap();
        assert!(scratch.create().is_err());
    }

    #[test]
    fn a_cache_others_can_replace_is_not_used_or_swept() {
        let temp = super::super::shared_temp();
        let shared = temp.path().join("shared");
        // Replaceable before any session exists, so no sweep ever finds it safe.
        let cache = shared.join("cache");
        let stale = cache_base(&cache).join("stale");
        fs::create_dir_all(&stale).unwrap();
        fs::set_permissions(stale.parent().unwrap(), fs::Permissions::from_mode(0o700)).unwrap();
        // Only `shared` is unsafe, whatever the umask.
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&shared, fs::Permissions::from_mode(0o775)).unwrap();
        fs::set_permissions(temp.path(), fs::Permissions::from_mode(0o755)).unwrap();
        let scratch = Scratch::with_short_root(&cache, "session", None);
        sweep(&scratch.base);
        assert!(stale.exists());
        assert!(scratch.create().is_err());
    }

    #[test]
    fn short_root_is_preferred_and_falls_back_to_cache_when_unsafe() {
        let temp = super::super::shared_temp();
        let root = temp.path().canonicalize().unwrap();
        let cache = root.join("cache");
        let short = root.join("tmp");
        fs::create_dir(&cache).unwrap();
        fs::create_dir(&short).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&cache, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(&short, fs::Permissions::from_mode(0o1777)).unwrap();
        let s1 =
            Scratch::with_short_root(&cache, "550e8400-e29b-41d4-a716-446655440000", Some(&short));
        assert_eq!(s1.base(), short.join(format!("cc-{}", owned::euid())));
        assert_eq!(s1.path().file_name().unwrap().to_string_lossy().len(), 16);
        s1.create().unwrap();
        assert_eq!(fs::metadata(s1.base()).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(s1.path()).unwrap().mode() & 0o777, 0o700);
        // Same session derives the exact same directory.
        let s2 =
            Scratch::with_short_root(&cache, "550e8400-e29b-41d4-a716-446655440000", Some(&short));
        assert_eq!(s1.path(), s2.path());
        s1.close();
        s2.close();
        // World-writable non-private cc-<uid> triggers fallback to cache/scratch.
        fs::set_permissions(s1.base(), fs::Permissions::from_mode(0o777)).unwrap();
        let fallback = Scratch::with_short_root(&cache, "session-fallback", Some(&short));
        assert_eq!(fallback.base(), cache_base(&cache));
        fallback.create().unwrap();
        fallback.close();
        // Read-only owned cc-<uid> (0500) also triggers fallback to cache/scratch.
        fs::set_permissions(s1.base(), fs::Permissions::from_mode(0o500)).unwrap();
        let fallback_ro = Scratch::with_short_root(&cache, "session-fallback-ro", Some(&short));
        assert_eq!(fallback_ro.base(), cache_base(&cache));
        fs::set_permissions(s1.base(), fs::Permissions::from_mode(0o700)).unwrap();
        // Planted symlink at cc-<uid> also falls back to cache/scratch.
        fs::remove_dir_all(s1.base()).unwrap();
        symlink(&cache, s1.base()).unwrap();
        let fallback2 = Scratch::with_short_root(&cache, "session-fallback-2", Some(&short));
        assert_eq!(fallback2.base(), cache_base(&cache));
        // Unanchored short root (non-sticky world-writable) also falls back.
        fs::remove_file(s1.base()).unwrap();
        fs::set_permissions(&short, fs::Permissions::from_mode(0o777)).unwrap();
        let fallback3 = Scratch::with_short_root(&cache, "session-fallback-3", Some(&short));
        assert_eq!(fallback3.base(), cache_base(&cache));
        // Real `/tmp` path stays short.
        let real = Scratch::new(&cache, "550e8400-e29b-41d4-a716-446655440000");
        assert!(
            real.path().to_string_lossy().len() < 48,
            "{}",
            real.path().display()
        );
    }
}
