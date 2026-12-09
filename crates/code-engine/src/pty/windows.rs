//! A Windows PTY needs ConPTY wired into the child job at creation. A pipe
//! cannot provide terminal isolation, so refuse PTY calls before spawning.
use std::{
    io,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};
use tokio::{
    io::{AsyncRead, ReadBuf},
    process::Command,
};

pub(crate) enum Pty {}
pub(crate) struct Reader(pub Arc<Pty>);

impl Pty {
    pub fn open(_: &mut Command) -> io::Result<Arc<Self>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "pseudo-terminals are unavailable on Windows",
        ))
    }
    pub async fn write(&self, _: &[u8]) -> io::Result<()> {
        match *self {}
    }
    pub fn resize(&self, _: u16, _: u16) -> io::Result<()> {
        match *self {}
    }
    pub fn hangup_foreground(&self) {
        match *self {}
    }
    pub fn kill_foreground(&self) {
        match *self {}
    }
}

impl AsyncRead for Reader {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        _: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match *self.0 {}
    }
}
