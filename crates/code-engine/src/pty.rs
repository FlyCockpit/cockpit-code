//! Pseudoterminals for shell jobs and private user terminals.
#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub(crate) use unix::{Pty, Reader};
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::{Pty, Reader};
