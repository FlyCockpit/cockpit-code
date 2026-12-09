//! Collect a discovery command's output without letting its pipes or children
//! keep discovery running past its deadline.
use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    process::ExitStatus,
    time::{Duration, Instant},
};
#[cfg(unix)]
#[path = "unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "windows.rs"]
mod platform;

pub(super) fn location(
    program: &str,
    overrides: Option<&BTreeMap<String, String>>,
    cwd: &Path,
) -> (bool, Option<PathBuf>) {
    (
        platform::on_path(program),
        platform::locate(program, overrides, cwd),
    )
}

const STDOUT_LIMIT: usize = 4 * 1024 * 1024;
const STDERR_TAIL: usize = 8 * 1024;

#[derive(Debug)]
pub(super) enum Stop {
    Wait(io::Error),
    Cancelled,
    Timeout,
}

pub(super) struct Output {
    pub(super) status: Result<ExitStatus, Stop>,
    pub(super) stdout: Captured,
    pub(super) stderr: Captured,
    pub(super) read_failed: bool,
}

#[derive(Clone, Default)]
pub(super) struct Captured {
    pub(super) bytes: Vec<u8>,
    pub(super) over_limit: bool,
}

pub(super) fn run(
    argv: &[String],
    env: &BTreeMap<String, String>,
    cwd: Option<&Path>,
    timeout: Duration,
    cancelled: &dyn Fn() -> bool,
) -> io::Result<Output> {
    let (mut child, stdout, stderr) = platform::spawn(argv, env, cwd)?;
    let mut stdout = Capture::new(stdout, STDOUT_LIMIT, false);
    let mut stderr = Capture::new(stderr, STDERR_TAIL, true);
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Err(e) => break Err(Stop::Wait(e)),
            _ => {}
        }
        if cancelled() {
            break Err(Stop::Cancelled);
        }
        if Instant::now() >= deadline {
            break Err(Stop::Timeout);
        }
        if !(stdout.read() | stderr.read()) {
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    platform::terminate(child);
    // Everything the command wrote is in the pipes now; a descendant that
    // left the group may still hold them open, so there may be no end.
    let deadline = Instant::now() + Duration::from_secs(1);
    while Instant::now() < deadline && (stdout.read() | stderr.read()) {}
    #[cfg(windows)]
    let read_failed = stdout.read_failed || stderr.read_failed;
    #[cfg(unix)]
    let read_failed = false;
    Ok(Output {
        status,
        stdout: stdout.data,
        stderr: stderr.data,
        read_failed,
    })
}

/// A child's output pipe, read without blocking: a descendant that left the
/// process group may hold it open for as long as it lives.
struct Capture {
    pipe: platform::Pipe,
    #[cfg(windows)]
    read_failed: bool,
    limit: usize,
    /// Keep the last `limit` bytes instead of the first.
    last: bool,
    data: Captured,
}
impl Capture {
    fn new(pipe: platform::Pipe, limit: usize, last: bool) -> Self {
        Self {
            pipe,
            #[cfg(windows)]
            read_failed: false,
            limit,
            last,
            data: Captured::default(),
        }
    }
    /// Take what is there, at most one chunk; false when there was nothing.
    fn read(&mut self) -> bool {
        let mut chunk = [0; 16384];
        let read = match platform::read(&mut self.pipe, &mut chunk) {
            Ok(read @ 1..) => read,
            #[cfg(windows)]
            Err(_) => {
                self.read_failed = true;
                return false;
            }
            _ => return false,
        };
        let bytes = &mut self.data.bytes;
        bytes.extend_from_slice(&chunk[..read]);
        let excess = bytes.len().saturating_sub(self.limit);
        if excess > 0 {
            self.data.over_limit = true;
            if self.last {
                bytes.drain(..excess);
            } else {
                bytes.truncate(self.limit);
            }
        }
        true
    }
}
