//! Bounded filesystem subscriptions. Native writes carry exact authorship; disk events are debounced.
use crate::{Control, Session, schema::*, sessions, tools::ignore_files};
use notify::{EventKind, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubscriptionChange {
    pub path: PathBuf,
    pub source: Option<String>,
    pub text: String,
}
#[derive(Clone, Default)]
pub(crate) struct Pending {
    pub changes: BTreeMap<PathBuf, SubscriptionChange>,
    pub overflow: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct MetaStamp {
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    len: u64,
    #[cfg(unix)]
    ctime: i64,
    #[cfg(unix)]
    ctime_nsec: i64,
    #[cfg(not(unix))]
    modified: Option<SystemTime>,
}

fn meta_stamp(meta: &std::fs::Metadata) -> MetaStamp {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        MetaStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
    #[cfg(not(unix))]
    {
        MetaStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
        }
    }
}

/// Captures BOTH link (`symlink_metadata`) and resolved target (`metadata`) identity
/// and modification metadata, so editing a symlink's target in place always invalidates it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp {
    link: MetaStamp,
    target: Option<MetaStamp>,
}

pub(crate) fn file_stamp(path: &Path) -> Option<FileStamp> {
    let link = meta_stamp(&link_metadata(path).ok()?);
    let target = crate::paths::metadata(path).ok().map(|m| meta_stamp(&m));
    Some(FileStamp { link, target })
}

pub(crate) enum ApprovedPathCheck<T> {
    Allowed(T),
    DeferredSecretOp,
    ExplicitlyPrivate,
}

pub(crate) enum NonPrivateOutcome<T> {
    Read(T),
    ActiveSecretOp,
    PrivateHandled,
}

#[derive(Default)]
pub(crate) struct WatchState {
    staging: BTreeSet<PathBuf>,
    watcher: Option<notify::RecommendedWatcher>,
    watched: BTreeSet<PathBuf>,
    seen: BTreeMap<PathBuf, Option<String>>,
    memory: crate::file_notices::ReadMemory,
    secret_ops: usize,
    secret_ops_atomic: Arc<AtomicUsize>,
    secret_dirty: BTreeSet<PathBuf>,
    private_paths: BTreeSet<PathBuf>,
    /// Exact on-disk metadata stamps of user-approved guidance files exempted from
    /// `first_secret_shell_started_at` taint until modified again or another secret shell runs.
    approved_stamps: BTreeMap<PathBuf, FileStamp>,
    /// SHA-256 of the most recent verified non-secret `subscription_write_bytes` per path,
    /// cleared on any secret write to that path or when any `user_script` shell finishes.
    last_non_secret_write: BTreeMap<PathBuf, String>,
    /// Earliest start time of any `user_script` shell op (minus coarse-clock margin);
    /// never advanced forward so every file modified since then (even outside subscribed
    /// directories or uncached in `seen`) is suppressed across all automatic collectors.
    first_secret_shell_started_at: Option<SystemTime>,
}

impl WatchState {
    fn is_explicit_private(&self, path: &Path) -> bool {
        if self.private_paths.contains(path) {
            return true;
        }
        !self.private_paths.is_empty()
            && crate::paths::existing(path).is_ok_and(|c| self.private_paths.contains(&c))
    }

    fn matches_approved_stamp(&self, path: &Path) -> bool {
        if self.approved_stamps.is_empty() {
            return false;
        }
        let Some(stamp) = file_stamp(path) else {
            return false;
        };
        if self.approved_stamps.get(path) == Some(&stamp) {
            return true;
        }
        crate::paths::existing(path)
            .ok()
            .and_then(|c| self.approved_stamps.get(&c))
            == Some(&stamp)
    }

    pub(crate) fn has_secret_activity(&self) -> bool {
        self.secret_ops > 0
            || !self.private_paths.is_empty()
            || self.first_secret_shell_started_at.is_some()
    }

    pub(crate) fn path_is_private(&self, path: &Path) -> bool {
        if self.secret_ops > 0 || self.is_explicit_private(path) {
            return true;
        }
        if self
            .first_secret_shell_started_at
            .is_some_and(|started| changed_since(path, started))
        {
            return !self.matches_approved_stamp(path);
        }
        false
    }
}

/// RAII guard keeping subscription notifications suppressed across a `user_script`
/// write or shell operation even if the future is cancelled mid-flight.
/// Holds only the watch mutex + atomic counter (never `Arc<Control>`) to avoid cycles.
pub(crate) struct SecretSubscriptionGuard {
    watch: Arc<Mutex<WatchState>>,
    secret_ops_atomic: Arc<AtomicUsize>,
    written_path: Option<PathBuf>,
}

impl Drop for SecretSubscriptionGuard {
    fn drop(&mut self) {
        let mut state = self.watch.lock().unwrap();
        let dirty = std::mem::take(&mut state.secret_dirty);
        let written_canon = self
            .written_path
            .as_deref()
            .and_then(|p| crate::paths::existing(p).ok());
        for path in dirty {
            let sig = signature(&path);
            state.memory.forget(&path);
            state.seen.insert(path.clone(), sig.clone());
            let canon = crate::paths::existing(&path).ok();
            let is_target_of_this_write = self.written_path.as_deref().is_some_and(|w| {
                w == path.as_path()
                    || (written_canon.is_some() && written_canon.as_ref() == canon.as_ref())
            });
            let is_verified_non_secret = self.written_path.is_some()
                && !is_target_of_this_write
                && !state.is_explicit_private(&path)
                && sig.as_ref().is_some_and(|h| {
                    state.last_non_secret_write.get(&path) == Some(h)
                        || canon
                            .as_ref()
                            .and_then(|c| state.last_non_secret_write.get(c))
                            == Some(h)
                });
            if !is_verified_non_secret {
                if let Some(canon) = canon {
                    state.memory.forget(&canon);
                    state.approved_stamps.remove(&canon);
                    state.last_non_secret_write.remove(&canon);
                    state.private_paths.insert(canon);
                }
                state.approved_stamps.remove(&path);
                state.last_non_secret_write.remove(&path);
                state.private_paths.insert(path);
            }
        }
        if let Some(path) = self.written_path.as_deref() {
            state.memory.forget(path);
            let sig = signature(path);
            state.seen.insert(path.to_path_buf(), sig);
            state.approved_stamps.remove(path);
            state.last_non_secret_write.remove(path);
            state.private_paths.insert(path.to_path_buf());
            if let Ok(canon) = crate::paths::existing(path) {
                state.memory.forget(&canon);
                state.approved_stamps.remove(&canon);
                state.last_non_secret_write.remove(&canon);
                state.private_paths.insert(canon);
            }
        } else {
            // Any user_script shell can modify arbitrary unsubscribed/symlinked files
            // (including within a single coarse ctime tick), so invalidate all prior
            // guidance exemptions and non-secret write digests whenever a secret shell ends.
            state.approved_stamps.clear();
            state.last_non_secret_write.clear();
            // Fast stat check over known watched files; files outside `seen` (including
            // unsubscribed files and delayed OS notify events) are covered uniformly by
            // `first_secret_shell_started_at` + kernel `ctime` (`changed_since`).
            let existing: Vec<PathBuf> = state.seen.keys().cloned().collect();
            for path in existing {
                let sig = signature(&path);
                if state.seen.get(&path) != Some(&sig) {
                    state.memory.forget(&path);
                    state.seen.insert(path.clone(), sig);
                    if let Ok(canon) = crate::paths::existing(&path) {
                        state.memory.forget(&canon);
                        state.private_paths.insert(canon);
                    }
                    state.private_paths.insert(path);
                }
            }
        }
        state.secret_ops = state.secret_ops.saturating_sub(1);
        self.secret_ops_atomic.fetch_sub(1, Ordering::Release);
    }
}
const PATHS: usize = 256;
const BATCH: usize = 64;
/// The walk of one subscribed directory.
fn walk(root: &Path) -> anyhow::Result<ignore_files::Walk> {
    let stall = Duration::from_secs(1);
    let cancel = tokio_util::sync::CancellationToken::new();
    #[cfg(unix)]
    {
        let mut builder = ignore::WalkBuilder::new(root);
        builder.hidden(false);
        ignore_files::walk(builder, root, stall, &cancel)
    }
    #[cfg(windows)]
    ignore_files::walk_local(root, stall, &cancel, false, None)
}
fn link_metadata(path: &Path) -> std::io::Result<std::fs::Metadata> {
    #[cfg(unix)]
    return std::fs::symlink_metadata(path);
    #[cfg(windows)]
    crate::paths::metadata(path)
}

fn read_watched(path: &Path) -> std::io::Result<Vec<u8>> {
    #[cfg(unix)]
    return std::fs::read(path);
    #[cfg(windows)]
    {
        use std::io::{ErrorKind, Read};
        const MAX: u64 = 256 * 1024;
        code_config::windows_path::validate(path)?;
        let file = crate::file_text::open_nofollow(&std::path::absolute(path)?)?;
        let mut bytes = Vec::new();
        file.take(MAX + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(bytes)
    }
}

fn signature(path: &Path) -> Option<String> {
    let meta = crate::paths::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    // A credential-shaped file is never read just to notice a change.
    if meta.len() <= 256 * 1024 && !crate::sensitive_paths::credential_file(path) {
        read_watched(path).ok().map(|b| crate::context::digest(&b))
    } else {
        Some(format!("large:{}:{:?}", meta.len(), meta.modified().ok()))
    }
}
/// The state an agent's shell command started from.
pub(crate) struct CommandStart {
    at: SystemTime,
    pending: BTreeSet<PathBuf>,
}
/// Whether a file (including symlink targets), or for a deleted one its nearest
/// directory left, changed after `at`.
fn changed_since(path: &Path, at: SystemTime) -> bool {
    #[cfg(unix)]
    let meta_after = |meta: &std::fs::Metadata| {
        use std::os::unix::fs::MetadataExt;
        let changed = Duration::new(
            meta.ctime().max(0) as u64,
            meta.ctime_nsec().clamp(0, 999_999_999) as u32,
        );
        SystemTime::UNIX_EPOCH + changed >= at
    };
    #[cfg(windows)]
    let meta_after = |meta: &std::fs::Metadata| {
        // A metadata error cannot establish that this command made the edit.
        meta.modified().is_ok_and(|changed| changed >= at)
    };
    if crate::paths::metadata(path).is_ok_and(|m| meta_after(&m)) {
        return true;
    }
    let Some(meta) = path.ancestors().find_map(|p| link_metadata(p).ok()) else {
        return false;
    };
    meta_after(&meta)
}
fn changed_text(state: &WatchState, path: &Path) -> String {
    let text = state.memory.notice(path);
    if text.is_empty() {
        format!("{} changed; re-read it.", path.display())
    } else {
        text
    }
}
/// Records what `path` is now. The watcher reads on its own, never because
/// the agent saw a file, so the baseline of a watched directory (also one
/// restored on resume) and every later re-read only advance
/// ([`crate::file_notices::ReadMemory::advance`]): kept while it is the same
/// file, or a plain file the name leads straight to with no link on the way.
fn remember(state: &mut WatchState, path: &Path) {
    if state.seen.len() >= 4096 && !state.seen.contains_key(path) {
        state.seen.clear();
    }
    state.seen.insert(path.into(), signature(path));
    // Change notices never quote a credential-shaped file, so its text is
    // not kept.
    if crate::paths::metadata(path).is_ok_and(|m| m.len() <= 256 * 1024)
        && !crate::sensitive_paths::credential_file(path)
        && let Ok(bytes) = read_watched(path)
    {
        state.memory.advance(path, &bytes);
    }
}
fn directories(j: &sessions::Journal) -> BTreeSet<PathBuf> {
    j.subscriptions.values().flatten().cloned().collect()
}
impl Control {
    pub(crate) fn set_subscriptions(
        &self,
        agent: &str,
        values: &[PathBuf],
    ) -> Result<Vec<PathBuf>, EngineError> {
        if values.len() > 32 {
            return Err(EngineError::bad(
                "subscriptions are capped at 32 directories",
            ));
        }
        let cwd = {
            let j = self.journal.lock().unwrap();
            if !j.agents.contains_key(agent) {
                return Err(EngineError::bad("agent not found"));
            }
            j.executions
                .get(agent)
                .map(|e| e.cwd.clone())
                .unwrap_or_else(|| j.header.cwd.clone())
        };
        let resolver = crate::paths::Resolver::new(cwd);
        let mut paths = BTreeSet::new();
        for raw in values {
            let p = resolver
                .resolve(&raw.to_string_lossy())
                .map_err(|e| EngineError::bad(e.to_string()))?;
            if crate::paths::metadata(&p).is_ok_and(|meta| !meta.is_dir()) {
                return Err(EngineError::bad("subscriptions require directories"));
            }
            paths.insert(p);
        }
        let paths = paths.into_iter().collect::<Vec<_>>();
        {
            let j = self.journal.lock().unwrap();
            let roots = j
                .subscriptions
                .iter()
                .filter(|(id, _)| id.as_str() != agent)
                .flat_map(|(_, p)| p.iter())
                .chain(paths.iter())
                .collect::<BTreeSet<_>>();
            if roots.len() > 128 {
                return Err(EngineError::bad(
                    "subscriptions are capped at 128 distinct directories across the session",
                ));
            }
        }

        self.commit(
            agent,
            HistoryEvent::Subscriptions {
                paths: paths.clone(),
            },
        )?;
        self.refresh_subscription_watch()?;
        self.changed.notify_waiters();
        Ok(paths)
    }
    fn subscription_change(&self, change: SubscriptionChange) -> Result<(), EngineError> {
        let real = crate::paths::existing(&change.path).unwrap_or_else(|_| change.path.clone());
        let recipients = {
            let j = self.journal.lock().unwrap();
            j.subscriptions
                .iter()
                // A directory subscription carries no credential-shaped
                // file below it; subscribing to a credential-shaped
                // directory itself needed approval.
                .filter(|(_, paths)| {
                    paths.iter().any(|p| {
                        change.path.starts_with(p)
                            && !crate::sensitive_paths::credential_result(p, &change.path)
                            && !crate::sensitive_paths::credential_result(p, &real)
                    })
                })
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>()
        };
        for agent in recipients {
            self.commit(
                &agent,
                HistoryEvent::SubscriptionChanged {
                    change: change.clone(),
                },
            )?;
        }
        Ok(())
    }
    pub(crate) fn subscription_stage(&self, path: &Path) {
        let mut state = self.subscription_watch.lock().unwrap();
        if state.staging.len() >= 1024 {
            state.staging.clear();
        }
        state.staging.insert(path.into());
    }
    pub(crate) fn subscription_write_bytes(
        &self,
        agent: &str,
        path: &Path,
        bytes: &[u8],
    ) -> Result<(), EngineError> {
        // Register our committed revision before the watcher can consume its
        // echo. A subsequent editor replacement still belongs to the editor.
        let mut state = self.subscription_watch.lock().unwrap();
        let digest = crate::context::digest(bytes);
        if !state.is_explicit_private(path) {
            state
                .last_non_secret_write
                .insert(path.to_path_buf(), digest.clone());
            if let Ok(canon) = crate::paths::existing(path) {
                state.last_non_secret_write.insert(canon, digest);
            }
        }
        if state.path_is_private(path) {
            // Suppress notice without escalating a known non-secret write into `private_paths`
            // (so an unrelated concurrent secret op cannot permanently blacklist an approved write).
            state.memory.forget(path);
            state.seen.insert(path.into(), signature(path));
            return Ok(());
        }
        let text = state.memory.notice(path);
        if state.seen.len() >= 4096 && !state.seen.contains_key(path) {
            state.seen.clear();
        }
        let written = if bytes.len() <= 256 * 1024 {
            Some(crate::context::digest(bytes))
        } else {
            signature(path)
        };
        state.seen.insert(path.into(), written.clone());
        state.memory.remember(path, bytes);
        self.subscription_change(SubscriptionChange {
            path: path.into(),
            source: Some(agent.into()),
            text: if text.is_empty() {
                format!("{} changed; re-read it.", path.display())
            } else {
                text
            },
        })?;
        if signature(path) != written {
            let text = state.memory.notice(path);
            remember(&mut state, path);
            self.subscription_change(SubscriptionChange {
                path: path.into(),
                source: None,
                text,
            })?;
        }
        Ok(())
    }
    pub(crate) fn subscription_guard_secret_op(
        &self,
        written_path: Option<PathBuf>,
    ) -> SecretSubscriptionGuard {
        let secret_ops_atomic = {
            let mut state = self.subscription_watch.lock().unwrap();
            if written_path.is_none() && state.first_secret_shell_started_at.is_none() {
                state.first_secret_shell_started_at = Some(
                    SystemTime::now()
                        .checked_sub(Duration::from_millis(100))
                        .unwrap_or(SystemTime::UNIX_EPOCH),
                );
            }
            state.secret_ops += 1;
            state.secret_ops_atomic.fetch_add(1, Ordering::AcqRel);
            state.secret_ops_atomic.clone()
        };
        SecretSubscriptionGuard {
            watch: self.subscription_watch.clone(),
            secret_ops_atomic,
            written_path,
        }
    }
    pub(crate) fn is_private_path(&self, path: &Path) -> bool {
        self.subscription_watch
            .lock()
            .unwrap()
            .path_is_private(path)
    }
    /// Run `f` atomically while holding the subscription-watch lock ONLY if `path` is not
    /// private and no secret op is active, preventing check-then-read TOCTOU leaks.
    pub(crate) fn with_non_private_path<T>(&self, path: &Path, f: impl FnOnce() -> T) -> Option<T> {
        let state = self.subscription_watch.lock().unwrap();
        if state.path_is_private(path) {
            return None;
        }
        Some(f())
    }
    /// Run `f` atomically for a user-approved reviewer-guidance write when no secret op is
    /// in flight and `path` was not explicitly written by a `user_script`. When an earlier
    /// secret shell ran (`first_secret_shell_started_at` is set and `changed_since` holds),
    /// `f` must return the exact SHA-256 digest of the bytes read and that digest MUST match
    /// a verified non-secret `subscription_write_bytes` write (preventing a failed write +
    /// racing secret shell from hijacking approval).
    pub(crate) fn with_approved_guidance_path<T>(
        &self,
        path: &Path,
        f: impl FnOnce() -> (T, Option<String>),
    ) -> ApprovedPathCheck<T> {
        let mut state = self.subscription_watch.lock().unwrap();
        if state.secret_ops > 0 {
            return ApprovedPathCheck::DeferredSecretOp;
        }
        if state.is_explicit_private(path) {
            return ApprovedPathCheck::ExplicitlyPrivate;
        }
        let (out, digest) = f();
        let shell_tainted = state
            .first_secret_shell_started_at
            .is_some_and(|started| changed_since(path, started));
        if shell_tainted {
            let matches_non_secret = digest.as_ref().is_some_and(|d| {
                state.last_non_secret_write.get(path) == Some(d)
                    || crate::paths::existing(path)
                        .ok()
                        .and_then(|c| state.last_non_secret_write.get(&c))
                        == Some(d)
            });
            if !matches_non_secret {
                return ApprovedPathCheck::ExplicitlyPrivate;
            }
        }
        if let Some(stamp) = file_stamp(path) {
            state.approved_stamps.insert(path.to_path_buf(), stamp);
        }
        if let Ok(canon) = crate::paths::existing(path)
            && let Some(canon_stamp) = file_stamp(&canon)
        {
            state.approved_stamps.insert(canon, canon_stamp);
        }
        ApprovedPathCheck::Allowed(out)
    }
    /// Run `f` atomically while holding the subscription-watch lock ONLY if no secret op
    /// is currently active (`secret_ops == 0`), preventing tamper-restoration writes from
    /// racing with an in-flight `user_script` write.
    pub(crate) fn with_no_active_secret_op<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let state = self.subscription_watch.lock().unwrap();
        if state.secret_ops > 0 {
            return None;
        }
        Some(f())
    }
    /// Atomically check `path` under the subscription-watch lock:
    /// - If a secret op is active (`secret_ops > 0`), return `ActiveSecretOp` without
    ///   reading or modifying disk.
    /// - If `secret_ops == 0` and `path` is private, run `on_private` while holding the
    ///   watch lock so restoration + stamp capture cannot race with a new secret op.
    /// - Otherwise run `on_non_private` while holding the watch lock.
    pub(crate) fn with_non_private_or_restore<T>(
        &self,
        path: &Path,
        on_non_private: impl FnOnce() -> T,
        on_private: impl FnOnce(),
    ) -> NonPrivateOutcome<T> {
        let state = self.subscription_watch.lock().unwrap();
        if state.secret_ops > 0 {
            return NonPrivateOutcome::ActiveSecretOp;
        }
        if state.path_is_private(path) {
            on_private();
            return NonPrivateOutcome::PrivateHandled;
        }
        NonPrivateOutcome::Read(on_non_private())
    }
    pub(crate) fn subscription_write(
        &self,
        agent: &str,
        path: &Path,
    ) -> Result<String, EngineError> {
        let mut state = self.subscription_watch.lock().unwrap();
        let seen = signature(path);
        if state.path_is_private(path) {
            state.memory.forget(path);
            state.seen.insert(path.into(), seen);
            if state.secret_ops > 0 || state.is_explicit_private(path) {
                state.private_paths.insert(path.into());
            }
            return Ok(format!("{} changed", path.display()));
        }
        // The watcher may have told everyone of this revision already; a later one is its to tell.
        let told = state.seen.get(path) == Some(&seen);
        let text = changed_text(&state, path);
        if !told {
            remember(&mut state, path);
            state.seen.insert(path.into(), seen);
        }
        let change = SubscriptionChange {
            path: path.into(),
            source: Some(agent.into()),
            text: text.clone(),
        };
        // Published before the watcher can publish what comes next.
        if !told {
            self.subscription_change(change)?;
        } else if self.subscription_pending(agent, path) {
            self.commit(agent, HistoryEvent::SubscriptionChanged { change })?;
        }
        Ok(text)
    }
    fn subscription_pending(&self, agent: &str, path: &Path) -> bool {
        let j = self.journal.lock().unwrap();
        j.subscription_pending
            .get(agent)
            .is_some_and(|p| p.changes.contains_key(path))
    }
    /// What an agent's command starts from; `None` if it subscribes to nothing.
    pub(crate) fn subscription_command_start(&self, agent: &str) -> Option<CommandStart> {
        let j = self.journal.lock().unwrap();
        j.subscriptions.get(agent).filter(|d| !d.is_empty())?;
        let pending = j.subscription_pending.get(agent);
        Some(CommandStart {
            // File times come from a coarser clock.
            at: SystemTime::now() - Duration::from_millis(20),
            pending: pending
                .map(|p| p.changes.keys().cloned().collect())
                .unwrap_or_default(),
        })
    }
    /// Takes unexplained changes in the agent's subscribed directories since `start` as its
    /// own, except `foreign` files, and returns them.
    pub(crate) fn subscription_command_changes(
        &self,
        agent: &str,
        start: &CommandStart,
        foreign: impl Fn(&Path) -> bool,
    ) -> Vec<(PathBuf, String)> {
        let (roots, pending) = {
            let j = self.journal.lock().unwrap();
            let pending = j.subscription_pending.get(agent).map(|p| {
                let new = |c: &&SubscriptionChange| {
                    c.source.is_none() && !start.pending.contains(&c.path)
                };
                p.changes.values().filter(new).cloned().collect::<Vec<_>>()
            });
            (
                j.subscriptions.get(agent).cloned().unwrap_or_default(),
                pending.unwrap_or_default(),
            )
        };
        let mut changes = vec![];
        for mut change in pending {
            if !changed_since(&change.path, start.at) || foreign(&change.path) {
                continue;
            }
            let envelope = {
                let mut j = self.journal.lock().unwrap();
                // Not if a later change, perhaps another agent's, took its place.
                let same = j
                    .subscription_pending
                    .get(agent)
                    .and_then(|p| p.changes.get(&change.path))
                    .is_some_and(|c| c.source.is_none() && c.text == change.text);
                if !same {
                    continue;
                }
                change.source = Some(agent.into());
                // Others were already told.
                let event = HistoryEvent::SubscriptionChanged {
                    change: change.clone(),
                };
                let Ok(envelope) = j.append(agent, event) else {
                    continue;
                };
                envelope
            };
            self.emit(EngineEvent::Committed { envelope });
            changes.push((change.path, change.text));
        }
        // What the watcher has not seen yet, within the bounds of a new subscription.
        let began = std::time::Instant::now();
        let mut paths = roots
            .iter()
            .flat_map(|root| walk(root).into_iter().flatten())
            .take(1024)
            .take_while(|_| began.elapsed() < Duration::from_millis(150))
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            .map(ignore_files::WalkEntry::into_path)
            .collect::<Vec<_>>();
        let unseen = |state: &WatchState, path: &Path| {
            !state.path_is_private(path)
                && !state.staging.contains(path)
                && changed_since(path, start.at)
                && state.seen.get(path) != Some(&signature(path))
        };
        {
            let state = self.subscription_watch.lock().unwrap();
            let gone = state.seen.iter().filter(|(path, seen)| {
                seen.is_some()
                    && roots.iter().any(|r| path.starts_with(r))
                    && crate::paths::metadata(path).is_err()
            });
            paths.extend(gone.map(|(path, _)| path.clone()));
            paths.retain(|path| unseen(&state, path));
        }
        for path in paths {
            // As in a native write: the file's lock first, then the watcher's.
            let lock = crate::tools::path_barrier(&path);
            let _guard = lock.lock().unwrap();
            let state = self.subscription_watch.lock().unwrap();
            if foreign(&path) || !unseen(&state, &path) {
                continue;
            }
            drop(state);
            if let Ok(text) = self.subscription_write(agent, &path) {
                changes.push((path, text));
            }
        }
        changes
    }
    pub(crate) fn deliver_subscriptions(&self, agent: &str) -> Result<(), EngineError> {
        let (envelope, changes, overflow) = {
            let mut j = self.journal.lock().unwrap();
            let pending = j
                .subscription_pending
                .get(agent)
                .cloned()
                .unwrap_or_default();
            if pending.changes.is_empty() && !pending.overflow {
                return Ok(());
            }
            let changes = pending.changes.into_values().collect::<Vec<_>>();
            let mut text =
                String::from("Subscribed paths changed (other agents or external editor):\n");
            let mut overflow = pending.overflow;
            for change in &changes {
                if text.len() + change.text.len() > 8192 {
                    overflow = true;
                    break;
                }
                text.push_str(&change.text);
                text.push('\n');
            }
            if overflow {
                text.push_str("Additional changes were coalesced or exceed this bounded notice; re-read subscribed paths.\n");
            }
            let envelope = j.append(
                agent,
                HistoryEvent::SubscriptionNotice {
                    changes: changes.clone(),
                    overflow,
                    text,
                },
            )?;
            (envelope, changes, overflow)
        };
        self.emit(EngineEvent::Committed { envelope });
        self.emit(EngineEvent::SubscriptionNotice {
            agent_id: agent.into(),
            changes,
            overflow,
        });
        Ok(())
    }
    fn refresh_subscription_watch(&self) -> Result<(), EngineError> {
        let roots = {
            let j = self.journal.lock().unwrap();
            directories(&j)
        };
        let actual = roots
            .iter()
            .filter_map(|p| {
                let mut p = p.clone();
                while !crate::paths::metadata(&p).is_ok_and(|meta| meta.is_dir()) {
                    if !p.pop() {
                        return None;
                    }
                }
                Some(p)
            })
            .collect::<BTreeSet<_>>();
        let mut state = self.subscription_watch.lock().unwrap();
        let previous = state.watched.clone();
        for path in previous.difference(&actual) {
            if let Some(w) = state.watcher.as_mut() {
                let _ = w.unwatch(path);
            }
        }
        for path in actual.difference(&previous) {
            state
                .watcher
                .as_mut()
                .ok_or_else(|| EngineError::bad("filesystem subscription watcher is unavailable"))?
                .watch(path, RecursiveMode::Recursive)
                .map_err(|e| EngineError::bad(e.to_string()))?;
            let started = std::time::Instant::now();
            for entry in walk(path)
                .into_iter()
                .flatten()
                .take(1024)
                .take_while(|_| started.elapsed() < Duration::from_millis(150))
                .filter_map(Result::ok)
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
                .take(256)
            {
                if !state.path_is_private(entry.path()) {
                    remember(&mut state, entry.path());
                }
            }
        }
        state.watched = actual;
        Ok(())
    }
    pub(crate) fn start_subscription_watch(self: &Arc<Self>) -> Result<(), EngineError> {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return Ok(());
        };
        let weak = Arc::downgrade(self);
        let cancel = self.health_cancel.clone();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<(PathBuf, bool)>(PATHS);
        let overflow = Arc::new(AtomicBool::new(false));
        let flag = overflow.clone();
        let secret_ops_atomic = self
            .subscription_watch
            .lock()
            .unwrap()
            .secret_ops_atomic
            .clone();
        let watcher =
            notify::recommended_watcher(move |event: Result<notify::Event, notify::Error>| {
                match event {
                    Ok(event)
                        if matches!(
                            event.kind,
                            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                        ) =>
                    {
                        let during_secret = secret_ops_atomic.load(Ordering::Acquire) > 0;
                        for path in event.paths {
                            if tx.try_send((path, during_secret)).is_err() {
                                flag.store(true, Ordering::Relaxed);
                            }
                        }
                    }
                    Err(_) => {
                        flag.store(true, Ordering::Relaxed);
                    }
                    _ => {}
                }
            })
            .map_err(|e| EngineError::bad(e.to_string()))?;
        self.subscription_watch.lock().unwrap().watcher = Some(watcher);
        self.refresh_subscription_watch()?;
        runtime.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_millis(300));
            loop {
                tokio::select! {_=cancel.cancelled()=>break,_=tick.tick()=>{}}
                let Some(control) = weak.upgrade() else {
                    break;
                };
                let roots = {
                    let j = control.journal.lock().unwrap();
                    directories(&j)
                };
                let mut paths: BTreeMap<PathBuf, bool> = BTreeMap::new();
                while let Ok((path, during_secret)) = rx.try_recv() {
                    if let Some(flag_entry) = paths.get_mut(&path) {
                        *flag_entry |= during_secret;
                    } else if paths.len() < PATHS {
                        paths.insert(path, during_secret);
                    } else {
                        overflow.store(true, Ordering::Relaxed);
                    }
                }
                for (path, during_secret) in paths {
                    if !roots.iter().any(|p| path.starts_with(p))
                        || crate::paths::metadata(&path).is_ok_and(|meta| meta.is_dir())
                    {
                        continue;
                    }
                    let mut state = control.subscription_watch.lock().unwrap();
                    // Check secret_ops INSIDE the same critical section that reads disk
                    // so no user_script write/shell can race between tick checks.
                    if state.secret_ops > 0 {
                        state.secret_dirty.insert(path);
                        continue;
                    }
                    if during_secret || state.path_is_private(&path) {
                        let hash = signature(&path);
                        state.memory.forget(&path);
                        state.seen.insert(path.clone(), hash.clone());
                        let is_verified_non_secret = hash.as_ref().is_some_and(|h| {
                            state.last_non_secret_write.get(&path) == Some(h)
                                || crate::paths::existing(&path)
                                    .ok()
                                    .and_then(|c| state.last_non_secret_write.get(&c))
                                    == Some(h)
                        });
                        if (during_secret && !is_verified_non_secret)
                            || state.secret_ops > 0
                            || state.is_explicit_private(&path)
                        {
                            if let Ok(canon) = crate::paths::existing(&path) {
                                state.memory.forget(&canon);
                                state.private_paths.insert(canon);
                            }
                            state.private_paths.insert(path);
                        }
                        continue;
                    }
                    if state.staging.contains(&path) {
                        continue;
                    }
                    let hash = signature(&path);
                    if hash.is_none() && !state.seen.contains_key(&path) {
                        continue;
                    }
                    if state.seen.get(&path).is_some_and(|old| *old == hash) {
                        continue;
                    }
                    let text = changed_text(&state, &path);
                    remember(&mut state, &path);
                    state.seen.insert(path.clone(), hash);
                    if control
                        .subscription_change(SubscriptionChange {
                            path,
                            source: None,
                            text,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                if overflow.swap(false, Ordering::Relaxed) {
                    let agents = control
                        .journal
                        .lock()
                        .unwrap()
                        .subscriptions
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>();
                    for agent in agents {
                        let _ = control.commit(&agent, HistoryEvent::SubscriptionOverflow);
                    }
                }
            }
        });
        Ok(())
    }
}
impl Session {
    pub fn subscriptions(&self) -> BTreeMap<String, Vec<PathBuf>> {
        self.control.journal.lock().unwrap().subscriptions.clone()
    }
    pub fn set_subscriptions(
        &self,
        agent_id: &str,
        paths: Vec<PathBuf>,
    ) -> Result<Vec<PathBuf>, EngineError> {
        self.control.set_subscriptions(agent_id, &paths)
    }
}
pub(crate) fn apply_pending(pending: &mut Pending, change: SubscriptionChange) {
    if pending.changes.len() >= BATCH && !pending.changes.contains_key(&change.path) {
        pending.overflow = true;
    } else {
        pending.changes.insert(change.path.clone(), change);
    }
}
pub(crate) async fn task_subscriptions(
    state: &crate::State,
    id: &str,
    paths: &[PathBuf],
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<(), EngineError> {
    let cwd = state
        .control
        .journal
        .lock()
        .unwrap()
        .executions
        .get(id)
        .map(|e| e.cwd.clone())
        .unwrap_or_else(|| state.cwd.clone());
    let resolver = crate::paths::Resolver::new(cwd.clone());
    for raw in paths {
        let named = raw.to_string_lossy();
        let path = resolver
            .resolve(&named)
            .map_err(|e| EngineError::bad(e.to_string()))?;
        let call = ToolCall {
            id: uuid::Uuid::new_v4().to_string(),
            name: "read".into(),
            arguments: serde_json::json!({"path":named}),
            complete: true,
        };
        let mut operation = state.metadata_operation(call, Some(path));
        operation.cwd = cwd.clone();
        if operation.outside() || crate::permissions::credential_operation(&operation) {
            state
                .gate
                .authorize(&operation, cancel)
                .await
                .map_err(|e| EngineError::bad(e.to_string()))?;
        }
    }
    state.control.set_subscriptions(id, paths)?;
    Ok(())
}
pub(crate) fn file_signature(path: &Path) -> Option<String> {
    signature(path)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ignore_files::tests::{blocking_tree, in_time};

    #[test]
    fn an_ignore_file_that_blocks_cannot_hang_a_subscription() {
        let temp = blocking_tree();
        in_time("the subscription", move || {
            let mut entries = walk(temp.path()).unwrap();
            let names: Vec<_> = entries
                .by_ref()
                .flatten()
                .map(|e| e.file_name().to_owned())
                .collect();
            assert!(names.contains(&"a.rs".into()), "{names:?}");
            assert!(!names.contains(&"b.rs".into()), "{names:?}");
            assert_eq!(entries.skipped().len(), 1);
        });
    }
}
