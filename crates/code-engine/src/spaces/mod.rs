//! Directories outside an agent's cwd that it may write in as if inside.
#[cfg(unix)]
mod owned;
#[cfg(windows)]
#[path = "windows/owned.rs"]
mod owned;
#[cfg(unix)]
mod scratch;
#[cfg(windows)]
#[path = "windows/scratch.rs"]
mod scratch;
mod temp;
use scratch::Scratch;
use std::{
    io,
    path::{Path, PathBuf},
};
use temp::Temp;

/// What a session may write in beyond its agents' cwds.
pub(crate) struct Spaces {
    scratch: Scratch,
    /// The project's commands may run files in the scratch directory.
    scratch_in_project: bool,
    temp: Temp,
}
impl Spaces {
    /// `project` is the session's own directory.
    pub(crate) fn new(
        directories: &code_config::Directories,
        session: &str,
        project: &Path,
    ) -> Self {
        Self::with_temp(directories, session, project, crate::paths::temp_dirs())
    }
    pub(crate) fn with_temp(
        directories: &code_config::Directories,
        session: &str,
        project: &Path,
        temp: Vec<PathBuf>,
    ) -> Self {
        let scratch = Scratch::new(&directories.cache, session);
        Self::from_scratch(directories, scratch, project, temp)
    }
    #[cfg(all(test, unix))]
    pub(crate) fn with_cache_scratch(
        directories: &code_config::Directories,
        session: &str,
        project: &Path,
    ) -> Self {
        let scratch = Scratch::with_short_root(&directories.cache, session, None);
        Self::from_scratch(directories, scratch, project, crate::paths::temp_dirs())
    }
    fn from_scratch(
        directories: &code_config::Directories,
        scratch: Scratch,
        project: &Path,
        temp: Vec<PathBuf>,
    ) -> Self {
        let own = vec![
            directories.config.clone(),
            directories.data.clone(),
            directories.cache.clone(),
            scratch.base().to_owned(),
        ];
        Self {
            scratch_in_project: scratch.path().starts_with(project),
            scratch,
            temp: Temp::new(temp, own, project),
        }
    }
    /// The scratch directory, unless its writes are reviewed.
    pub(crate) fn unreviewed(&self) -> Option<&Path> {
        (cfg!(unix) && !self.scratch_in_project).then(|| self.scratch())
    }
    /// Never part of a temporary directory.
    pub(crate) fn own(&self) -> &[PathBuf] {
        self.temp.own()
    }
    /// The temporary directories writes may go to.
    pub(crate) fn temp(&self) -> &[PathBuf] {
        self.temp.roots()
    }
    /// The session's scratch directory, which may not exist yet.
    pub(crate) fn scratch(&self) -> &Path {
        self.scratch.path()
    }
    /// Scratch is available for use only on platforms with ownership checks.
    pub(crate) fn scratch_location(&self) -> Option<&Path> {
        cfg!(unix).then(|| self.scratch())
    }
    pub(crate) fn scratch_notice(&self) -> String {
        self.scratch_location().map_or_else(
            || "Scratch directory unavailable.".into(),
            |path| format!("Scratch directory: {}.", path.display()),
        )
    }
    /// The scratch directories of all sessions.
    pub(crate) fn scratch_base(&self) -> &Path {
        self.scratch.base()
    }
    pub(crate) fn create_scratch(&self) -> io::Result<()> {
        self.scratch.create()
    }
    /// Deletes the scratch directory; the session is over.
    pub(crate) fn close(&self) {
        self.scratch.close();
    }
    /// The space a resolved write target lies in. Refused in the scratch
    /// directory of another session, unless the agent works in it, and when
    /// symlinks lead the `named` path out of a temporary directory.
    pub(crate) fn of(
        &self,
        #[cfg_attr(windows, allow(unused_variables))] named: &Path,
        target: &Path,
        cwd: &Path,
    ) -> anyhow::Result<Option<Space>> {
        let inside = target.starts_with(cwd);
        if !inside && self.scratch.belongs_to_another(target) {
            anyhow::bail!("this is another session's scratch directory; writes there are refused");
        }
        #[cfg(unix)]
        if self.temp.escapes(named) {
            anyhow::bail!(
                "{} leaves the temporary directory through a symlink; writes there are refused (it leads to {})",
                named.display(),
                target.display()
            );
        }
        if target.starts_with(self.scratch()) {
            let space = Space {
                root: self.scratch().to_owned(),
                reviewed: inside || self.scratch_in_project,
            };
            return Ok((self.create_scratch().is_ok() && space.holds(target)).then_some(space));
        }
        if inside {
            return Ok(None);
        }
        Ok(self.temp.root_of(target).map(|root| Space {
            root: root.to_owned(),
            reviewed: true,
        }))
    }
}

/// Absolute, with every symlink resolved, whether it exists or not.
fn resolve(path: &Path) -> PathBuf {
    let path = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    crate::paths::Resolver::new(PathBuf::from("/"))
        .resolve_literal(&path.to_string_lossy())
        .unwrap_or(path)
}

/// A temporary directory inside one that other users can write in, as `/tmp`.
/// The default one may be below a private directory (macOS's per-user one is),
/// where nothing could be replaced whatever the modes below it. `/tmp` must
/// be root's and sticky (or this user's), as on Linux and macOS.
#[cfg(all(test, unix))]
fn shared_temp() -> tempfile::TempDir {
    tempfile::tempdir_in("/tmp").expect("these tests need a writable /tmp")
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
    #[cfg(unix)]
    pub(crate) fn create_parents(&self, path: &Path) -> io::Result<()> {
        owned::create_parents(&self.root, path)
    }
}
