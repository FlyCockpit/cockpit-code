//! Local traversal on Windows. Read only local ignore files through the same
//! checked filesystem boundary as regular tool reads.
use super::{Walk, WalkEntry, read_small};
use anyhow::Result;
use ignore::{
    Error,
    gitignore::{Gitignore, GitignoreBuilder},
};
use std::{
    fs::Metadata,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, mpsc::SyncSender, mpsc::sync_channel},
    time::Duration,
};
use tokio_util::sync::CancellationToken;

pub(crate) fn walk_local(
    root: &Path,
    stall: Duration,
    cancel: &CancellationToken,
    hidden: bool,
    maximum: Option<u64>,
) -> Result<Walk> {
    let root = crate::paths::existing(root)?;
    let (sender, entries) = sync_channel(64);
    let token = cancel.clone();
    std::thread::Builder::new()
        .name("directory-walk".into())
        .spawn(move || {
            if let Err(error) = traverse(&root, &sender, &token, hidden, maximum) {
                let _ = sender.send(Err(error));
            }
        })?;
    Ok(Walk {
        entries,
        refused: Arc::new(Mutex::new(Vec::new())),
        cancel: cancel.clone(),
        stalled: false,
        stall,
    })
}

fn traverse(
    root: &Path,
    sender: &SyncSender<Result<WalkEntry, Error>>,
    cancel: &CancellationToken,
    hidden: bool,
    maximum: Option<u64>,
) -> Result<(), Error> {
    let metadata = crate::paths::metadata(root).map_err(Error::Io)?;
    if metadata.is_file() {
        if maximum.is_none_or(|limit| metadata.len() <= limit) {
            let _ = sender.send(Ok(WalkEntry {
                path: root.into(),
                metadata,
            }));
        }
        return Ok(());
    }
    let mut directories = vec![(root.to_owned(), Arc::new(Vec::<Gitignore>::new()))];
    while let Some((directory, parent_rules)) = directories.pop() {
        if cancel.is_cancelled() {
            return Ok(());
        }
        let scan = scan_directory(&directory, parent_rules, &mut directories, hidden, maximum);
        match scan {
            Ok(entries) => {
                for entry in entries {
                    if cancel.is_cancelled() || sender.send(Ok(entry)).is_err() {
                        return Ok(());
                    }
                }
            }
            Err(error) => {
                if sender
                    .send(Err(Error::Io(std::io::Error::other(error))))
                    .is_err()
                {
                    return Ok(());
                }
            }
        }
    }
    Ok(())
}

fn scan_directory(
    directory: &Path,
    parent_rules: Arc<Vec<Gitignore>>,
    directories: &mut Vec<(PathBuf, Arc<Vec<Gitignore>>)>,
    hidden: bool,
    maximum: Option<u64>,
) -> Result<Vec<WalkEntry>> {
    let mut local = GitignoreBuilder::new(directory);
    // Local rules are sufficient to walk safely. Never open .git worktree
    // pointers or git-config paths while traversing model-supplied directories.
    for name in [".gitignore", ".ignore"] {
        let path = directory.join(name);
        if let Some(bytes) = read_small(&path)? {
            for line in String::from_utf8_lossy(&bytes).lines() {
                local.add_line(Some(path.clone()), line)?;
            }
        }
    }
    let mut rules = parent_rules;
    let local = local.build()?;
    if !local.is_empty() {
        Arc::make_mut(&mut rules).push(local);
    }
    let mut entries = code_config::windows_path::directory_names(directory, hidden)?;
    entries.sort_unstable();
    let mut files = Vec::new();
    let mut children = Vec::new();
    for (name, is_dir) in entries {
        if name.eq_ignore_ascii_case(".git") || (hidden && name.to_string_lossy().starts_with('.'))
        {
            continue;
        }
        let path = directory.join(name);
        if rules
            .iter()
            .rev()
            .find_map(|rules| match rules.matched(&path, is_dir) {
                ignore::Match::None => None,
                ignore::Match::Ignore(_) => Some(true),
                ignore::Match::Whitelist(_) => Some(false),
            })
            == Some(true)
        {
            continue;
        }
        if is_dir {
            children.push((path, rules.clone()));
        } else if let Ok(metadata) = crate::paths::metadata(&path)
            && metadata.is_file()
            && maximum.is_none_or(|limit| metadata.len() <= limit)
        {
            files.push(WalkEntry { path, metadata });
        }
    }
    directories.extend(children.into_iter().rev());
    Ok(files)
}

impl WalkEntry {
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn into_path(self) -> PathBuf {
        self.path
    }

    pub(crate) fn file_type(&self) -> Option<std::fs::FileType> {
        Some(self.metadata.file_type())
    }

    pub(crate) fn metadata(&self) -> Result<Metadata, Error> {
        Ok(self.metadata.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_ignore_rules_do_not_open_repository_pointers() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(
            root.path().join(".git"),
            r"gitdir: \\server\share\repository",
        )
        .unwrap();
        std::fs::write(root.path().join(".gitignore"), "skip.txt\n").unwrap();
        std::fs::write(root.path().join("skip.txt"), "ignored").unwrap();
        std::fs::write(root.path().join("keep.txt"), "visible").unwrap();
        let files: Vec<_> = walk_local(
            root.path(),
            Duration::from_secs(2),
            &CancellationToken::new(),
            true,
            None,
        )
        .unwrap()
        .map(|entry| entry.unwrap().path().file_name().unwrap().to_owned())
        .collect();
        assert_eq!(files, ["keep.txt"]);
    }
}
