//! Keeps a directory walk from opening an ignore file that could block it (a
//! FIFO, a terminal) or never end (a device): such an open cannot be cancelled.
use super::read_bytes;
use anyhow::{Result, bail};
use ignore::WalkBuilder;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Ignore files above this count as unending.
const MAX_BYTES: u64 = 1024 * 1024;

/// Makes `walk` pass over every directory below `root` with such an ignore
/// file; they are listed once the walk is done. Fails when the walk could not
/// even start. Replaces the walk's entry filter.
pub(crate) fn guard(walk: &mut WalkBuilder, root: &Path) -> Result<Arc<Mutex<Vec<PathBuf>>>> {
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
fn unreadable(dir: &Path) -> Option<PathBuf> {
    opened_in(dir).into_iter().find(|path| blocks(path))
}

fn blocks(path: &Path) -> bool {
    std::fs::metadata(path).is_ok_and(|m| !m.is_dir() && !(m.is_file() && m.len() <= MAX_BYTES))
}

/// An ignore file's bytes, without ever blocking on it. None when there is
/// nothing to read; an error when it is no small regular file.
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
