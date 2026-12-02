//! Directories outside an agent's cwd that it may write in as if inside.
mod owned;
mod scratch;
use scratch::Scratch;
use std::{
    io,
    path::{Path, PathBuf},
};

/// What a session may write in beyond its agents' cwds.
pub(crate) struct Spaces {
    scratch: Scratch,
}
impl Spaces {
    pub(crate) fn new(directories: &code_config::Directories, session: &str) -> Self {
        Self {
            scratch: Scratch::new(&directories.cache, session),
        }
    }
    /// The session's scratch directory, which may not exist yet.
    pub(crate) fn scratch(&self) -> &Path {
        self.scratch.path()
    }
    pub(crate) fn create_scratch(&self) -> io::Result<()> {
        self.scratch.create()
    }
    /// Deletes the scratch directory; the session is over.
    pub(crate) fn close(&self) {
        self.scratch.close();
    }
    /// The space a resolved write target lies in. Refused in the scratch
    /// directory of another session, unless the agent works in it.
    pub(crate) fn of(&self, target: &Path, cwd: &Path) -> anyhow::Result<Option<Space>> {
        if target.starts_with(cwd) {
            return Ok(None);
        }
        if self.scratch.belongs_to_another(target) {
            anyhow::bail!("this is another session's scratch directory; writes there are refused");
        }
        let space = Space {
            root: self.scratch().to_owned(),
            reviewed: false,
        };
        Ok((target.starts_with(&space.root)
            && self.create_scratch().is_ok()
            && space.holds(target))
        .then_some(space))
    }
}

/// A directory a write may go to without being outside.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Space {
    root: PathBuf,
    /// Writes follow the permission mode, as inside the cwd.
    pub(crate) reviewed: bool,
}
impl Space {
    /// Whether `path`, symlinks resolved, can be written here without touching
    /// anything of another user, now and until it is written.
    pub(crate) fn holds(&self, path: &Path) -> bool {
        owned::can_write(&self.root, path)
    }
    /// Creates the missing directories `path` needs, following no symlink.
    pub(crate) fn create_parents(&self, path: &Path) -> io::Result<()> {
        owned::create_parents(&self.root, path)
    }
}
