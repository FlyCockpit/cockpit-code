//! Keeps a directory walk from opening an ignore file that could block it (a
//! FIFO, a terminal) or never end (a device): such an open cannot be cancelled.
//! What still blocks, a file swapped in meanwhile or one of the user's own git
//! files, is left behind on its thread.
#[cfg(unix)]
use super::read_bytes;
use anyhow::{Result, bail};
#[cfg(unix)]
pub(crate) use ignore::DirEntry as WalkEntry;
#[cfg(unix)]
use ignore::WalkBuilder;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        mpsc::{Receiver, RecvTimeoutError},
    },
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::walk_local;

#[cfg(windows)]
pub(crate) struct WalkEntry {
    path: PathBuf,
    metadata: std::fs::Metadata,
}

/// Ignore files above this count as unending.
const MAX_BYTES: u64 = 1024 * 1024;
/// How long a walk may go without an entry.
pub(crate) const STALL: Duration = Duration::from_secs(10);
/// How soon a waiting walk sees a cancellation.
const POLL: Duration = Duration::from_millis(50);

/// The entries of a walk that cannot hang its caller.
pub(crate) struct Walk {
    entries: Receiver<Result<WalkEntry, ignore::Error>>,
    refused: Arc<Mutex<Vec<PathBuf>>>,
    cancel: CancellationToken,
    stall: Duration,
    stalled: bool,
}

/// Walks `root` past directories whose ignore files could block. Fails when
/// the walk could not even start. Replaces the builder's entry filter.
#[cfg(unix)]
pub(crate) fn walk(
    mut builder: WalkBuilder,
    root: &Path,
    stall: Duration,
    cancel: &CancellationToken,
) -> Result<Walk> {
    let refused = guard(&mut builder, root)?;
    let (tx, entries) = std::sync::mpsc::sync_channel(64);
    std::thread::Builder::new()
        .name("directory-walk".into())
        .spawn(move || {
            for entry in builder.build() {
                if tx.send(entry).is_err() {
                    break;
                }
            }
        })?;
    Ok(Walk {
        entries,
        refused,
        cancel: cancel.clone(),
        stall,
        stalled: false,
    })
}

impl Iterator for Walk {
    type Item = Result<WalkEntry, ignore::Error>;
    /// Ends early when the walk stalls or is cancelled.
    fn next(&mut self) -> Option<Self::Item> {
        let began = Instant::now();
        while !self.stalled && !self.cancel.is_cancelled() {
            match self.entries.recv_timeout(POLL.min(self.stall)) {
                Ok(entry) => return Some(entry),
                Err(RecvTimeoutError::Disconnected) => return None,
                Err(RecvTimeoutError::Timeout) => self.stalled = began.elapsed() >= self.stall,
            }
        }
        None
    }
}

impl Walk {
    /// What the walk left out so far.
    pub(crate) fn skipped(&self) -> Vec<String> {
        let refused = self.refused.lock().unwrap();
        let mut skipped: Vec<_> = refused
            .iter()
            .map(|file| {
                format!(
                    "{}: ignore file is not a small regular file; its directory was skipped",
                    file.display()
                )
            })
            .collect();
        if self.stalled {
            skipped.push("the directory walk stopped responding; the rest was skipped".into());
        }
        skipped
    }
}

/// Makes `walk` pass over every directory below `root` with such an ignore
/// file; they are listed once the walk is done. Fails when the walk could not
/// even start. Replaces the walk's entry filter.
#[cfg(unix)]
fn guard(walk: &mut WalkBuilder, root: &Path) -> Result<Arc<Mutex<Vec<PathBuf>>>> {
    // A directory's ignore files are read with those of all its parents.
    if root.is_dir() {
        for dir in std::fs::canonicalize(root)?.ancestors() {
            if let Some(file) = unreadable(dir) {
                bail!("ignore file {} is not a small regular file", file.display());
            }
        }
    }
    let refused = Arc::new(Mutex::new(vec![]));
    let found = refused.clone();
    walk.filter_entry(move |entry| {
        let file = entry
            .file_type()
            .filter(|kind| kind.is_dir())
            .and_then(|_| unreadable(entry.path()));
        let readable = file.is_none();
        found.lock().unwrap().extend(file);
        readable
    });
    Ok(refused)
}

/// The first of the files the walker opens for `dir` that is no small regular
/// file. Missing ones and directories end its read at once.
#[cfg(unix)]
fn unreadable(dir: &Path) -> Option<PathBuf> {
    opened_in(dir).into_iter().find(|path| blocks(path))
}

#[cfg(unix)]
fn blocks(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !m.is_dir() && !(m.is_file() && m.len() <= MAX_BYTES))
}

/// An ignore file's bytes, without ever blocking on it. None when there is
/// nothing to read; an error when it is no small regular file.
#[cfg(unix)]
pub(crate) fn read_small(path: &Path) -> Result<Option<Vec<u8>>> {
    use std::io::ErrorKind;
    let path = match std::fs::canonicalize(path) {
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        path => path?,
    };
    if path.is_dir() {
        return Ok(None);
    }
    if blocks(&path) {
        bail!("ignore file {} is not a small regular file", path.display());
    }
    Ok(Some(read_bytes(&path)?))
}

/// The files the walker opens for `dir`.
#[cfg(unix)]
pub(crate) fn opened_in(dir: &Path) -> Vec<PathBuf> {
    let first_line = |path: &Path| {
        let bytes = read_small(path).ok()??;
        let text = String::from_utf8_lossy(&bytes);
        text.lines().next().map(str::to_owned)
    };
    let mut files = vec![dir.join(".ignore"), dir.join(".gitignore")];
    let git = dir.join(".git");
    let exclude = |git: &Path| git.join("info/exclude");
    if git.is_file() {
        // A linked worktree: `.git` names its directory, whose `commondir`
        // names the repository's. Relative names are the walker's own reading.
        files.push(git.clone());
        if let Some(line) = first_line(&git)
            && let Some(git) = line.strip_prefix("gitdir: ")
        {
            let git = Path::new(git);
            let common = git.join("commondir");
            files.push(common.clone());
            if let Some(line) = first_line(&common) {
                let common = if line.starts_with('.') {
                    git.join(line)
                } else {
                    PathBuf::from(line)
                };
                files.push(exclude(&common));
            }
        }
    } else {
        files.push(exclude(&git));
    }
    files
}

#[cfg(windows)]
pub(crate) fn read_small(path: &Path) -> Result<Option<Vec<u8>>> {
    use std::io::{ErrorKind, Read};
    let path = std::path::absolute(path)?;
    let file = match crate::file_text::open_nofollow(&path) {
        Ok(file) => file,
        Err(error)
            if matches!(
                error.kind(),
                ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::IsADirectory
            ) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        bail!("ignore file {} is not a small regular file", path.display());
    }
    Ok(Some(bytes))
}

#[cfg(windows)]
pub(crate) fn opened_in(dir: &Path) -> Vec<PathBuf> {
    vec![dir.join(".ignore"), dir.join(".gitignore")]
}

#[cfg(all(test, unix))]
pub(crate) mod tests {
    use super::*;

    /// A source file, and a directory whose ignore file blocks its reader.
    pub(crate) fn blocking_tree() -> tempfile::TempDir {
        let temp = tempfile::tempdir().unwrap();
        std::fs::write(temp.path().join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::create_dir(temp.path().join("deep")).unwrap();
        std::fs::write(temp.path().join("deep/b.rs"), "fn b() {}\n").unwrap();
        let made = std::process::Command::new("mkfifo")
            .arg(temp.path().join("deep/.ignore"))
            .status();
        assert!(made.unwrap().success());
        temp
    }

    /// Runs `work` on its own thread: one that blocks cannot be cancelled.
    pub(crate) fn in_time<T: Send + 'static>(
        what: &str,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(work()));
        rx.recv_timeout(Duration::from_secs(20))
            .unwrap_or_else(|_| panic!("{what} hung"))
    }

    /// A walk that blocks until the sender is dropped, and what tells that it does.
    fn stuck(
        root: &Path,
        stall: Duration,
        cancel: &CancellationToken,
    ) -> (Walk, Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (held, released) = std::sync::mpsc::channel();
        let (block, blocked) = std::sync::mpsc::channel();
        let released = Mutex::new(released);
        let mut builder = WalkBuilder::new(root);
        // Stands for an open that blocks.
        builder.sort_by_file_path(move |_, _| {
            let _ = block.send(());
            let _ = released.lock().unwrap().recv();
            std::cmp::Ordering::Equal
        });
        (walk(builder, root, stall, cancel).unwrap(), blocked, held)
    }

    #[test]
    fn a_walk_that_blocks_is_left_behind() {
        let temp = tempfile::tempdir().unwrap();
        for name in ["a", "b"] {
            std::fs::write(temp.path().join(name), "").unwrap();
        }
        let cancel = CancellationToken::new();
        let root = temp.path().to_owned();
        // What a walk leaves out; it ends although its thread is still held.
        let skipped = |mut walk: Walk| {
            in_time("the walk", move || {
                assert!(walk.by_ref().flatten().count() <= 1);
                walk.skipped()
            })
        };
        let (walk, blocked, held) = stuck(&root, Duration::from_millis(200), &cancel);
        assert!(skipped(walk)[0].contains("stopped responding"));
        blocked.recv().unwrap();
        drop(held);
        // A cancellation ends the wait at once.
        let (walk, blocked, held) = stuck(&root, Duration::from_secs(600), &cancel);
        let canceller = std::thread::spawn(move || {
            blocked.recv().unwrap();
            cancel.cancel();
        });
        assert!(skipped(walk).is_empty());
        canceller.join().unwrap();
        drop(held);
    }
}
