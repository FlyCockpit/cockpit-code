//! The Unix scratch lifecycle relies on ownership checks and locks on the
//! directory itself. Scope stays reserved, with creation and cleanup disabled.
use std::{
    io,
    path::{Path, PathBuf},
};

pub(super) struct Scratch {
    base: PathBuf,
    path: PathBuf,
}
impl Scratch {
    pub(super) fn new(cache: &Path, session: &str) -> Self {
        let base = super::resolve(cache).join("scratch");
        Self {
            path: base.join(session),
            base,
        }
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
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "session scratch directories are unavailable on Windows",
        ))
    }
    pub(super) fn close(&self) {}
}
