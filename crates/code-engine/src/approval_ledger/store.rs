//! Project and global rules, kept in the user's data directory, never in the
//! project: a repository cannot bring rules with it, and nothing can be committed.
//! Sessions share the files; each change is made under a lock and written whole.
//! A file that cannot be read is never used and never overwritten.
use super::{ENDED_KEPT, Kind, LedgerEntry, Level, Origin};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Mutex,
};

#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

/// Where the digest of what the engine last wrote to each file is kept.
const PINS: &str = "pins.json";
/// The largest file read.
const LARGEST: u64 = 64 * 1024 * 1024;

struct Anchor {
    #[cfg(windows)]
    _top: crate::windows_fs::PrivateDirectory,
    #[cfg(windows)]
    _projects: Option<crate::windows_fs::PrivateDirectory>,
}

/// The rules of one level as loaded.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Stored {
    pub entries: Vec<LedgerEntry>,
    /// Why its file cannot be used: then nothing of it is.
    pub error: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Levels {
    pub project: Stored,
    pub global: Stored,
}
impl Levels {
    pub fn entries(&self) -> impl Iterator<Item = &LedgerEntry> {
        self.project.entries.iter().chain(&self.global.entries)
    }
    /// Why a level cannot be used, if one cannot.
    pub fn error(&self) -> Option<&str> {
        self.project
            .error
            .as_deref()
            .or(self.global.error.as_deref())
    }
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct File {
    version: u32,
    level: Level,
    /// The project's root, for a project's file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    root: Option<PathBuf>,
    entries: Vec<LedgerEntry>,
}
/// What identifies one version of a file and whether it can be read: a write
/// replaces it, a change of its mode moves its ctime. `Err`: it could not be
/// looked at, and is read again every time.
type Stamp = Result<Option<[i64; 8]>, ()>;

pub(crate) struct Store {
    /// `approval-ledger` in the data directory.
    dir: PathBuf,
    /// Why nothing may be written there: it lies inside the project, where a
    /// rule could be committed.
    inside: Option<String>,
    /// The project's root: the git top level of the session's directory, or the
    /// directory itself.
    root: PathBuf,
    /// What was loaded last; held while a load is read and installed, so an
    /// older load never replaces a newer one.
    seen: Mutex<Option<Vec<Stamp>>>,
    /// Held while the user's rules change in this session: one change at a time.
    turn: Mutex<()>,
}
impl Store {
    pub fn new(data: &Path, cwd: &Path) -> Self {
        let cwd = crate::paths::existing(cwd).unwrap_or_else(|_| cwd.into());
        let root = cwd
            .ancestors()
            .find(|p| crate::paths::metadata(&p.join(".git")).is_ok())
            .unwrap_or(&cwd)
            .to_path_buf();
        let dir = existing(data).join("approval-ledger");
        // The rules are still read: they are the user's own, and a level that
        // went unread would drop its restrictions.
        let inside = dir.starts_with(&root).then(|| {
            format!(
                "the data directory {} is inside the project {}, so project and global rules cannot be kept from here: start the session in the project's own directory, or set COCKPIT_CODE_HOME or XDG_DATA_HOME outside it",
                data.display(),
                root.display()
            )
        });
        Self {
            dir,
            inside,
            root,
            seen: Mutex::new(None),
            turn: Mutex::new(()),
        }
    }
    /// Runs `change`, a change of the user's rules, after any other one of this
    /// session's has finished.
    pub fn one_at_a_time<T>(&self, change: impl FnOnce() -> T) -> T {
        let _turn = self.turn.lock().unwrap_or_else(|e| e.into_inner());
        change()
    }
    /// Where the project's and the global rules are kept.
    pub fn paths(&self) -> (PathBuf, PathBuf) {
        (self.path(Level::Project), self.path(Level::Global))
    }
    /// Whether `path` is one of the ledger's own files, which only the engine
    /// writes.
    pub fn holds(&self, path: &Path) -> bool {
        existing(path).starts_with(existing(&self.dir)) || path.starts_with(&self.dir)
    }
    /// Why nothing can be written, if it cannot.
    pub fn read_only(&self) -> Option<&str> {
        self.inside.as_deref()
    }
    fn path(&self, level: Level) -> PathBuf {
        match level {
            Level::Global => self.dir.join("global.json"),
            _ => {
                let key = Sha256::digest(self.root.to_string_lossy().as_bytes());
                self.dir
                    .join("projects")
                    .join(format!("{}.json", crate::hex::hex(&key)))
            }
        }
    }
    /// Loads both levels if a file changed since the last load, and gives them to
    /// `install` before any other load can.
    pub fn load(&self, install: impl FnOnce(Levels)) {
        let (project, global) = (self.path(Level::Project), self.path(Level::Global));
        // The files, their pins and the directories that hold them.
        let watched = [
            &project,
            &global,
            &self.dir.join(PINS),
            &self.dir,
            &self.dir.join("projects"),
        ];
        let stamps: Vec<Stamp> = watched.iter().map(|p| stamp(p)).collect();
        let mut seen = self.seen.lock().unwrap_or_else(|e| e.into_inner());
        let known = stamps.iter().all(Result::is_ok);
        if known && seen.as_ref() == Some(&stamps) {
            return;
        }
        *seen = known.then_some(stamps);
        // Read as one engine write left both the file and its pin.
        let shared = self.shared();
        let stored = |level: Level, path: &Path| match shared
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|guard| {
                if guard.is_some() {
                    self.read(level, path)
                } else {
                    Ok(vec![])
                }
            }) {
            // From inside the project, anything there may have been put there:
            // only restrictions, which can only forbid, are used.
            Ok(entries) => Stored {
                entries: entries
                    .into_iter()
                    .filter(|e| self.inside.is_none() || e.kind == Kind::Restriction)
                    .map(|mut e| {
                        // Words there are no user's for sure: no review reads them.
                        e.source.withdrawn |= self.inside.is_some();
                        e
                    })
                    .collect(),
                error: None,
            },
            Err(error) => Stored {
                entries: vec![],
                error: Some(error),
            },
        };
        install(Levels {
            project: stored(Level::Project, &project),
            global: stored(Level::Global, &global),
        });
    }
    /// The entries in the file of `level`.
    fn read(&self, level: Level, path: &Path) -> Result<Vec<LedgerEntry>, String> {
        let bad = |why: String| {
            format!(
                "the {} approval ledger {} {why}",
                level.name(),
                path.display()
            )
        };
        let file = match crate::file_text::open_nofollow(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // Gone though Cockpit Code wrote it: its restrictions must not go with it.
                return match self.pin(path)? {
                    Some(_) => Err(bad("was removed outside Cockpit Code".into())),
                    None => Ok(vec![]),
                };
            }
            Err(e) => return Err(bad(format!("cannot be read: {e}"))),
        };
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            return Err(bad("is not a regular file".into()));
        }
        let mut bytes = Vec::new();
        file.take(LARGEST + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| bad(format!("cannot be read: {e}")))?;
        if bytes.len() as u64 > LARGEST {
            return Err(bad("is too large".into()));
        }
        let parsed: File =
            serde_json::from_slice(&bytes).map_err(|e| bad(format!("is corrupt: {e}")))?;
        let root = (level == Level::Project).then(|| self.root.clone());
        let mut ids = std::collections::BTreeSet::new();
        let valid = parsed.version == 1
            && parsed.level == level
            && parsed.root == root
            && parsed.entries.iter().all(|e| {
                // Only what the engine writes: a stored rule never lifts, waits,
                // allows one time or keeps the user's words whole.
                let plain = e.lifts.is_empty()
                    && e.awaiting.is_none()
                    && !e.once
                    && e.kept.is_none()
                    && e.origin == Origin::Writer;
                plain && e.level == level && ids.insert(e.id.as_str())
            });
        if !valid {
            return Err(bad("is corrupt: it does not hold this level's rules".into()));
        }
        if self.pin(path)? != Some(crate::hex::hex(&Sha256::digest(&bytes))) {
            return Err(bad("was changed outside Cockpit Code".into()));
        }
        Ok(parsed.entries)
    }
    /// The digest of what the engine last wrote to `path`, if it did.
    fn pin(&self, path: &Path) -> Result<Option<String>, String> {
        let name = path.strip_prefix(&self.dir).unwrap_or(path);
        Ok(self.pins()?.remove(&name.to_string_lossy().into_owned()))
    }
    fn pins(&self) -> Result<BTreeMap<String, String>, String> {
        let path = self.dir.join(PINS);
        let opened = crate::file_text::open_nofollow(&path);
        let read = opened.and_then(|file| {
            if !file.metadata()?.is_file() {
                return Err(std::io::Error::other("not a regular file"));
            }
            let mut bytes = vec![];
            file.take(LARGEST).read_to_end(&mut bytes)?;
            Ok(bytes)
        });
        match read {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| {
                format!(
                    "the approval ledger's pins {} are corrupt: {e}",
                    path.display()
                )
            }),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(format!(
                "the approval ledger's pins {} cannot be read: {e}",
                path.display()
            )),
        }
    }
    /// Whether the ledger's directories are where they seem: no link takes them
    /// elsewhere, such as into a project.
    #[cfg(unix)]
    fn anchored(&self) -> Result<Option<Anchor>, String> {
        for dir in [self.dir.clone(), self.dir.join("projects")] {
            match std::fs::symlink_metadata(&dir) {
                Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => {
                    return Err(format!(
                        "the approval ledger's directory {} is not a plain directory",
                        dir.display()
                    ));
                }
            }
        }
        Ok(Some(Anchor {}))
    }
    #[cfg(windows)]
    fn anchored(&self) -> Result<Option<Anchor>, String> {
        let checked = |path: &Path| match crate::windows_fs::private_dir(path) {
            Ok(dir) => Ok(Some(dir)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!(
                "cannot verify approval ledger directory {}: {error}",
                path.display()
            )),
        };
        let Some(top) = checked(&self.dir)? else {
            return Ok(None);
        };
        let projects = checked(&self.dir.join("projects"))?;
        Ok(Some(Anchor {
            _top: top,
            _projects: projects,
        }))
    }

    fn shared(&self) -> Result<Option<(Anchor, Option<Lock>)>, String> {
        self.anchored()?
            .map(|anchor| Lock::shared(&self.dir.join(".lock")).map(|lock| (anchor, lock)))
            .transpose()
    }
    /// Marks the words of each `(session, message)` withdrawn in every stored
    /// rule from it, at both levels: no review may read them any more.
    pub fn forget(&self, messages: &[(String, String)]) -> Result<(), String> {
        let from = |e: &LedgerEntry| {
            let source = (e.source.session.clone(), e.source.message.clone());
            !e.source.withdrawn && messages.contains(&source)
        };
        // Untouched unless it holds them; one inside the project is never
        // written. A level that cannot be read now is tried again later, and does
        // not keep the other from being marked.
        if self.inside.is_some() {
            return Ok(());
        }
        let mark = |level: Level| -> Result<(), String> {
            if !self.read_level(level)?.iter().any(from) {
                return Ok(());
            }
            self.change(level, |entries| {
                for e in entries.iter_mut().filter(|e| from(e)) {
                    e.source.withdrawn = true;
                }
                Ok(())
            })
        };
        let project = mark(Level::Project);
        let global = mark(Level::Global);
        project.and(global)
    }
    fn read_level(&self, level: Level) -> Result<Vec<LedgerEntry>, String> {
        let _shared = self.shared()?;
        if _shared.is_none() {
            return Ok(vec![]);
        }
        self.read(level, &self.path(level))
    }
    /// Changes the rules of `level` with `change`, under the lock, and writes them
    /// whole. Nothing is written where the file cannot be read.
    pub fn change<T>(
        &self,
        level: Level,
        change: impl FnOnce(&mut Vec<LedgerEntry>) -> Result<T, String>,
    ) -> Result<T, String> {
        if let Some(why) = &self.inside {
            return Err(why.clone());
        }
        let path = self.path(level);
        let dir = path.parent().ok_or("no directory")?;
        #[cfg(unix)]
        let private = |dir: &Path| {
            std::fs::create_dir_all(dir)?;
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
        };
        #[cfg(windows)]
        let private = |dir: &Path| {
            if let Some(parent) = dir.parent() {
                std::fs::create_dir_all(parent)?;
            }
            match crate::windows_fs::create_private_dir(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
            crate::windows_fs::private_dir(dir).map(drop)
        };
        let top = &self.dir;
        self.anchored()?;
        private(top)
            .and_then(|_| private(dir))
            .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        let _anchor = self
            .anchored()?
            .ok_or("the approval ledger directory disappeared")?;
        let _lock = Lock::take(&top.join(".lock"))?;
        let mut entries = self.read(level, &path)?;
        let result = change(&mut entries)?;
        prune(&mut entries);
        let file = File {
            version: 1,
            level,
            root: (level == Level::Project).then(|| self.root.clone()),
            entries,
        };
        let bytes = serde_json::to_vec_pretty(&file).map_err(|e| e.to_string())?;
        // The pin first: a reader holds the shared lock, so it sees both or neither.
        let before = self.pins()?;
        let mut pins = before.clone();
        let name = path
            .strip_prefix(top)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        pins.insert(name, crate::hex::hex(&Sha256::digest(&bytes)));
        let json = |pins: &BTreeMap<String, String>| {
            serde_json::to_vec_pretty(pins).map_err(|e| e.to_string())
        };
        let failed = |e: std::io::Error| format!("cannot write {}: {e}", path.display());
        write(&top.join(PINS), &json(&pins)?).map_err(failed)?;
        if let Err(e) = write(&path, &bytes) {
            // The file is as it was: so must its pin be.
            let _ = write(&top.join(PINS), &json(&before)?);
            return Err(failed(e));
        }
        Ok(result)
    }
}
/// Ends the live stored rule `id` with `why`. The words of its message no longer
/// count: no stored rule from that message gives them to a review.
pub(crate) fn end(entries: &mut [LedgerEntry], id: &str, why: &str) -> Result<(), String> {
    let Some(at) = entries.iter().position(|e| e.id == id && e.live()) else {
        return Err("the rule changed meanwhile".into());
    };
    entries[at].ended = Some(why.into());
    let from = (
        entries[at].source.session.clone(),
        entries[at].source.message.clone(),
    );
    for e in entries.iter_mut() {
        if (&e.source.session, &e.source.message) == (&from.0, &from.1) {
            e.source.withdrawn = true;
        }
    }
    Ok(())
}
/// The deepest existing directory of `path`, resolved, with the rest after it.
fn existing(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut at = path;
    loop {
        if let Ok(found) = crate::paths::existing(at) {
            return rest.iter().rev().fold(found, |p, part| p.join(part));
        }
        match (at.parent(), at.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                at = parent;
            }
            _ => return path.into(),
        }
    }
}
#[cfg(unix)]
fn stamp(path: &Path) -> Stamp {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some([
            meta.dev() as i64,
            meta.ino() as i64,
            meta.size() as i64,
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
            meta.mode() as i64,
        ])),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}
#[cfg(windows)]
fn stamp(_: &Path) -> Stamp {
    // Reload both levels across process boundaries. Portable Metadata lacks
    // the file-change time needed to cache a decision after an ACL change.
    Err(())
}
/// Keeps the newest ended entries.
fn prune(entries: &mut Vec<LedgerEntry>) {
    let ended = entries.iter().filter(|e| !e.live()).count();
    let mut over = ended.saturating_sub(ENDED_KEPT);
    entries.retain(|e| {
        let drop = over > 0 && !e.live();
        over -= usize::from(drop);
        !drop
    });
}
fn write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|e| e.error)?;
    // Replaced: a failure to sync the directory loses at most durability, so the
    // file and its pin stay as written.
    let _ = std::fs::File::open(dir).and_then(|d| d.sync_all());
    Ok(())
}
/// Held while a change is read, made and written; other processes wait.
struct Lock {
    _file: std::fs::File,
}
impl Lock {
    fn take(path: &Path) -> Result<Self, String> {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).read(true).write(true);
        #[cfg(unix)]
        options
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        #[cfg(windows)]
        crate::windows_fs::lock_options(&mut options);
        let file = options
            .open(path)
            .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
        #[cfg(windows)]
        crate::windows_fs::check_lock(&file).map_err(|e| e.to_string())?;
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            return Err(format!("{} is not a regular file", path.display()));
        }
        #[cfg(unix)]
        if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        #[cfg(windows)]
        file.lock().map_err(|e| e.to_string())?;
        Ok(Self { _file: file })
    }
    /// Held while one reads; writers wait. `None` where nothing was ever written.
    fn shared(path: &Path) -> Result<Option<Self>, String> {
        #[cfg(unix)]
        let opened = crate::file_text::open_nofollow(path);
        #[cfg(windows)]
        let opened = {
            let mut options = std::fs::OpenOptions::new();
            options.read(true);
            crate::windows_fs::lock_options(&mut options);
            options.open(path).and_then(|file| {
                crate::windows_fs::check_lock(&file)?;
                Ok(file)
            })
        };
        let file = match opened {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("cannot open {}: {e}", path.display())),
        };
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            return Err(format!("{} is not a regular file", path.display()));
        }
        #[cfg(unix)]
        if unsafe { libc::flock(std::os::fd::AsRawFd::as_raw_fd(&file), libc::LOCK_SH) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        #[cfg(windows)]
        file.lock_shared().map_err(|e| e.to_string())?;
        Ok(Some(Self { _file: file }))
    }
}
#[cfg(all(test, unix))]
#[path = "tests/store.rs"]
mod tests;
