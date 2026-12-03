//! Writes below a directory that other users may write in too.
use std::{
    fs, io,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::Path,
};

pub(super) fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}
pub(super) fn private(meta: &fs::Metadata) -> bool {
    meta.is_dir() && meta.uid() == euid() && meta.mode() & 0o077 == 0
}
/// Only the owners of its entries (and its own) can replace one.
fn fixed(meta: &fs::Metadata) -> bool {
    meta.is_dir() && (meta.mode() & 0o022 == 0 || meta.mode() & 0o1000 != 0)
}
/// Whether no other user can put another directory in place of this one.
/// `dir` must be resolved: a symlink in it (macOS's `/var`) counts as unsafe.
pub(super) fn anchored(dir: &Path) -> bool {
    dir.parent()
        .is_some_and(|parent| chain(parent, false).unwrap_or(false))
}
/// Creates what is missing of `dir`, privately. False, with nothing created
/// there, where another user could replace a part of it.
pub(super) fn create_anchored(dir: &Path) -> io::Result<bool> {
    chain(dir, true)
}
fn chain(dir: &Path, create: bool) -> io::Result<bool> {
    let mut dirs: Vec<_> = dir.ancestors().collect();
    dirs.reverse();
    // Nobody else gets below a private directory.
    let mut sealed = false;
    for dir in dirs {
        let mut meta = fs::symlink_metadata(dir);
        if create && matches!(&meta, Err(e) if e.kind() == io::ErrorKind::NotFound) {
            match fs::DirBuilder::new().mode(0o700).create(dir) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                _ => meta = fs::symlink_metadata(dir),
            }
        }
        let meta = meta?;
        let trusted = meta.uid() == 0 || meta.uid() == euid();
        if !(meta.is_dir() && trusted && (sealed || fixed(&meta))) {
            return Ok(false);
        }
        sealed |= private(&meta);
    }
    Ok(true)
}
/// Whether the directories from `root` to `dir` are this user's and no other
/// user can replace one; they need not all exist. None when not.
fn exist(root: &Path, dir: &Path) -> Option<bool> {
    let meta = fs::symlink_metadata(root).ok()?;
    // The root itself may belong to root, as `/tmp` does.
    let shared = meta.uid() == 0 && meta.mode() & 0o1000 != 0;
    if !fixed(&meta) || !(meta.uid() == euid() || shared) {
        return None;
    }
    // Nobody else gets below a private directory.
    let mut sealed = private(&meta);
    let mut dirs: Vec<_> = dir.ancestors().take_while(|dir| *dir != root).collect();
    dirs.reverse();
    for dir in dirs {
        match fs::symlink_metadata(dir) {
            Ok(meta) if meta.is_dir() && meta.uid() == euid() && (sealed || fixed(&meta)) => {
                sealed |= private(&meta);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Some(false),
            _ => return None,
        }
    }
    Some(true)
}
/// Whether every existing part of `path` below `root` belongs to this user and
/// none is a symlink or has a second name. Nobody else can then replace one.
pub(super) fn can_write(root: &Path, path: &Path) -> bool {
    let Some(parent) = path.parent().filter(|parent| parent.starts_with(root)) else {
        return false;
    };
    match exist(root, parent) {
        None => false,
        Some(false) => true,
        Some(true) => match fs::symlink_metadata(path) {
            Ok(meta) => meta.is_file() && meta.uid() == euid() && meta.nlink() == 1,
            Err(e) => e.kind() == io::ErrorKind::NotFound,
        },
    }
}
/// Creates the directories between `root` and `path`. One that appears
/// meanwhile counts only if it is this user's.
pub(super) fn create_parents(root: &Path, path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    let mut dirs: Vec<_> = parent.ancestors().take_while(|dir| *dir != root).collect();
    dirs.reverse();
    for dir in dirs {
        match fs::DirBuilder::new().mode(0o755).create(dir) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
            _ => {}
        }
        if exist(root, dir) != Some(true) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is not this user's directory", dir.display()),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn only_this_users_plain_files_and_safe_directories_are_writable() {
        let temp = super::super::shared_temp();
        let base = temp.path().canonicalize().unwrap();
        fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
        let root = base.join("root");
        let mode = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        fs::create_dir(&root).unwrap();
        mode(&root, 0o700);
        let writable = |path: &str| can_write(&root, &root.join(path));
        assert!(writable("new") && writable("a/b/new"));
        assert!(!can_write(&root, &root) && !can_write(&root, &base.join("new")));
        fs::write(root.join("file"), "").unwrap();
        assert!(writable("file"));
        // A second name of a file, a link, a file used as a directory.
        fs::hard_link(root.join("file"), base.join("other")).unwrap();
        assert!(!writable("file"));
        symlink(&base, root.join("link")).unwrap();
        assert!(!writable("link") && !writable("link/new"));
        assert!(!writable("file/new"));
        mode(&root, 0o755);
        fs::create_dir(root.join("dir")).unwrap();
        mode(&root.join("dir"), 0o755);
        assert!(!writable("dir") && writable("dir/new"));
        // Others could replace entries of these, unless sticky.
        mode(&root.join("dir"), 0o777);
        assert!(!writable("dir/new"));
        mode(&root.join("dir"), 0o775);
        assert!(!writable("dir/new"));
        mode(&root.join("dir"), 0o1777);
        assert!(writable("dir/new"));
        // They cannot get into a private directory.
        mode(&root.join("dir"), 0o777);
        mode(&root, 0o700);
        assert!(writable("dir/new"));
        mode(&root.join("dir"), 0o755);
        mode(&root, 0o777);
        assert!(!writable("new"));
        mode(&root, 0o1777);
        assert!(writable("new"));
        // Nor is a root safe in a directory others can write in.
        assert!(anchored(&root));
        mode(&base, 0o777);
        assert!(!anchored(&root));
        mode(&base, 0o1777);
        assert!(anchored(&root));
    }

    #[test]
    fn parents_are_created_through_no_symlink() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        let (root, outside) = (base.join("root"), base.join("outside"));
        fs::create_dir(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(&outside).unwrap();
        create_parents(&root, &root.join("a/b/new")).unwrap();
        assert!(root.join("a/b").is_dir());
        symlink(&outside, root.join("link")).unwrap();
        assert!(create_parents(&root, &root.join("link/sub/new")).is_err());
        assert!(!outside.join("sub").exists());
    }
}
