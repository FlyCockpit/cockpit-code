//! Harness child process launch and lifecycle management.
//!
//! Guarantees:
//! - On Unix each harness has its own process group and a death-pipe watcher
//!   on fd 3 (created atomically with `O_CLOEXEC` on Linux or serialized under
//!   a spawn lock on other Unix OSes).
//! - On Windows each harness starts in a kill-on-close job that owns its
//!   descendant processes.
//! - Sensitive parent environment variables and inherited relay tokens are
//!   scrubbed before exec.
//! - Stderr is drained continuously into a bounded UTF-8 ring buffer with
//!   streaming token redaction before truncation so partial token suffixes can
//!   never leak across the truncation boundary.

use crate::{
    spec::{LaunchPlan, env_key_starts_with},
    types::{HarnessError, MAX_STDERR_TAIL_BYTES, RelayToken, Result},
};
#[cfg(windows)]
use code_engine::windows_process::Job;
use std::{
    env,
    io::{self, Read},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex},
    thread::JoinHandle,
    time::{Duration, Instant},
};

const GRACEFUL_EXIT_WAIT: Duration = Duration::from_secs(2);
#[cfg(not(windows))]
const SIGTERM_EXIT_WAIT: Duration = Duration::from_secs(2);

/// Serializes `pipe` + `FD_CLOEXEC` + `spawn` on Unix targets lacking `pipe2`.
#[cfg(all(unix, not(target_os = "linux")))]
static PIPE_SPAWN_LOCK: Mutex<()> = Mutex::new(());

/// Bounded UTF-8 tail buffer for child stderr diagnostics with streaming
/// token redaction performed before truncation.
struct StderrBuffer {
    bytes: Vec<u8>,
    secret: Option<Vec<u8>>,
}

impl StderrBuffer {
    fn new(secret: Option<RelayToken>) -> Self {
        let bytes = secret
            .map(|s| s.expose().as_bytes().to_vec())
            .filter(|b| !b.is_empty());
        Self {
            bytes: Vec::new(),
            secret: bytes,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        let prev_len = self.bytes.len();
        self.bytes.extend_from_slice(chunk);
        if let Some(secret) = &self.secret {
            let scan_from = prev_len.saturating_sub(secret.len().saturating_sub(1));
            replace_bytes_from(&mut self.bytes, scan_from, secret, b"[redacted]");
        }
        // Preserve up to `secret.len() - 1` extra bytes until redaction has seen
        // any split match, then cap cleanly on a UTF-8 character boundary.
        let keep_cap = MAX_STDERR_TAIL_BYTES
            + self
                .secret
                .as_ref()
                .map(|s| s.len().saturating_sub(1))
                .unwrap_or(0);
        if self.bytes.len() > keep_cap {
            let mut excess = self.bytes.len() - keep_cap;
            while excess < self.bytes.len() && (self.bytes[excess] & 0xC0) == 0x80 {
                excess += 1;
            }
            self.bytes.drain(..excess);
        }
    }

    fn text(&self) -> String {
        let mut slice = self.bytes.as_slice();
        if slice.len() > MAX_STDERR_TAIL_BYTES {
            let mut start = slice.len() - MAX_STDERR_TAIL_BYTES;
            while start < slice.len() && (slice[start] & 0xC0) == 0x80 {
                start += 1;
            }
            slice = &slice[start..];
        }
        // Withhold any trailing bytes that match a prefix of the secret token so
        // snapshots never expose an incomplete split token awaiting the next read.
        if let Some(secret) = &self.secret {
            let max_prefix = slice.len().min(secret.len().saturating_sub(1));
            for len in (1..=max_prefix).rev() {
                if slice.ends_with(&secret[..len]) {
                    slice = &slice[..slice.len() - len];
                    break;
                }
            }
        }
        String::from_utf8_lossy(slice).into_owned()
    }
}

fn replace_bytes_from(buf: &mut Vec<u8>, start: usize, needle: &[u8], replacement: &[u8]) {
    if needle.is_empty() || buf.len() < needle.len() || start >= buf.len() {
        return;
    }
    let mut out = Vec::with_capacity(buf.len());
    out.extend_from_slice(&buf[..start]);
    let mut i = start;
    while i < buf.len() {
        if i + needle.len() <= buf.len() && &buf[i..i + needle.len()] == needle {
            out.extend_from_slice(replacement);
            i += needle.len();
        } else {
            out.push(buf[i]);
            i += 1;
        }
    }
    *buf = out;
}

/// Running harness child process with process-group cleanup and stderr capture.
pub struct HarnessProcess {
    child: Child,
    pgid: i32,
    #[cfg(unix)]
    death_pipe_tx: Option<std::fs::File>,
    #[cfg(windows)]
    job: Job,
    stderr_buf: Arc<Mutex<StderrBuffer>>,
    stderr_thread: Option<JoinHandle<()>>,
    stderr_done: Option<std::sync::mpsc::Receiver<()>>,
    reaped: bool,
    group_cleaned: bool,
}

/// Stdio pipes split out from [`HarnessProcess`] for the JSON-RPC reader/writer.
pub struct HarnessIo {
    stdin: ChildStdin,
    stdout: ChildStdout,
}

impl HarnessIo {
    pub fn into_parts(self) -> (ChildStdin, ChildStdout) {
        (self.stdin, self.stdout)
    }
}

impl HarnessProcess {
    /// Spawn a harness child from a [`LaunchPlan`] in `cwd`.
    pub fn spawn(
        plan: &LaunchPlan,
        cwd: &Path,
        extra_env: &[(&str, &str)],
        redact_secret: Option<RelayToken>,
    ) -> Result<(Self, HarnessIo)> {
        #[cfg(all(unix, not(target_os = "linux")))]
        let _spawn_guard = PIPE_SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        #[cfg(unix)]
        let (mut cmd, death_pipe_tx, death_pipe_rx) = build_unix_command(plan, cwd, extra_env)?;
        #[cfg(not(unix))]
        let mut cmd = build_plain_command(plan, cwd, extra_env);

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let spawn_error = |err| {
            HarnessError::Startup(format!(
                "failed to spawn {}: {err}",
                plan.program().display()
            ))
        };
        #[cfg(windows)]
        let (mut child, job) = Job::spawn_std(&mut cmd).map_err(spawn_error)?;
        #[cfg(not(windows))]
        let mut child = cmd.spawn().map_err(spawn_error)?;
        // Parent closes read-end of the death pipe immediately after fork/exec.
        #[cfg(unix)]
        drop(death_pipe_rx);

        let pgid = child.id() as i32;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Startup("child stdin unavailable".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Startup("child stdout unavailable".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| HarnessError::Startup("child stderr unavailable".into()))?;

        let stderr_buf = Arc::new(Mutex::new(StderrBuffer::new(redact_secret)));
        let buf_clone = Arc::clone(&stderr_buf);
        let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let stderr_thread = std::thread::Builder::new()
            .name(format!("harness-stderr-{}", plan.name()))
            .spawn(move || {
                drain_stderr(stderr, buf_clone);
                let _ = done_tx.try_send(());
            })
            .ok();

        let proc = Self {
            child,
            pgid,
            #[cfg(unix)]
            death_pipe_tx: Some(death_pipe_tx),
            #[cfg(windows)]
            job,
            stderr_buf,
            stderr_thread,
            stderr_done: Some(done_rx),
            reaped: false,
            group_cleaned: false,
        };
        Ok((proc, HarnessIo { stdin, stdout }))
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn pgid(&self) -> i32 {
        self.pgid
    }

    /// Bounded, token-redacted snapshot of the child's stderr tail.
    pub fn stderr_tail(&self) -> String {
        self.stderr_buf
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .text()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait()?;
        if status.is_some() {
            self.reaped = true;
            self.cleanup_group_after_exit();
            self.join_stderr();
        }
        Ok(status)
    }

    /// Gracefully terminate the harness and its entire process group:
    /// wait briefly -> SIGTERM to `-pgid` -> wait briefly -> SIGKILL to `-pgid` -> reap.
    pub fn shutdown(&mut self) -> Option<ExitStatus> {
        if self.reaped {
            self.cleanup_group_after_exit();
            self.join_stderr();
            return None;
        }
        if let Some(status) = wait_until(&mut self.child, GRACEFUL_EXIT_WAIT) {
            self.reaped = true;
            self.cleanup_group_after_exit();
            self.join_stderr();
            return Some(status);
        }
        #[cfg(not(windows))]
        {
            signal_process_group(self.pgid, SignalKind::Term);
            if let Some(status) = wait_until(&mut self.child, SIGTERM_EXIT_WAIT) {
                self.reaped = true;
                self.cleanup_group_after_exit();
                self.join_stderr();
                return Some(status);
            }
        }
        self.kill_group();
        let _ = self.child.kill();
        let status = self.child.wait().ok();
        self.reaped = true;
        self.cleanup_group_after_exit();
        self.join_stderr();
        status
    }

    /// Forcefully terminate the process group immediately with a bounded wait
    /// for the stderr reader thread (so a detached grandchild holding stderr
    /// open can never block teardown).
    pub fn kill_now_bounded(&mut self, join_timeout: Duration) {
        #[cfg(unix)]
        {
            self.death_pipe_tx.take();
        }
        if !self.group_cleaned {
            self.kill_group();
            self.group_cleaned = true;
        }
        let _ = self.child.kill();
        if !self.reaped {
            let _ = self.child.wait();
            self.reaped = true;
        }
        self.join_stderr_bounded(join_timeout);
    }

    /// Forcefully terminate the process group immediately.
    pub fn kill_now(&mut self) {
        self.kill_now_bounded(Duration::from_secs(2));
    }

    fn cleanup_group_after_exit(&mut self) {
        #[cfg(unix)]
        {
            self.death_pipe_tx.take();
        }
        if !self.group_cleaned {
            // Ensure no lingering grandchildren or death-pipe watcher survive.
            self.kill_group();
            self.group_cleaned = true;
        }
    }

    fn kill_group(&self) {
        #[cfg(not(windows))]
        signal_process_group(self.pgid, SignalKind::Kill);
        #[cfg(windows)]
        self.job.terminate();
    }

    fn join_stderr(&mut self) {
        self.join_stderr_bounded(Duration::from_secs(2));
    }

    fn join_stderr_bounded(&mut self, timeout: Duration) {
        let Some(handle) = self.stderr_thread.take() else {
            return;
        };
        if let Some(done_rx) = self.stderr_done.take()
            && done_rx.recv_timeout(timeout).is_err()
        {
            // A detached descendant outside the process group still holds the
            // stderr pipe open; detach the reader thread instead of hanging.
            drop(handle);
            return;
        }
        let _ = handle.join();
    }
}

impl Drop for HarnessProcess {
    fn drop(&mut self) {
        if !self.reaped {
            self.kill_now();
        } else {
            self.cleanup_group_after_exit();
            self.join_stderr();
        }
    }
}

fn drain_stderr(mut stderr: impl Read, buf: Arc<Mutex<StderrBuffer>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match stderr.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                buf.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(&chunk[..n]);
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
}

fn wait_until(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let deadline = Instant::now() + limit;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            return Some(status);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(not(windows))]
#[derive(Clone, Copy)]
enum SignalKind {
    Term,
    Kill,
}

#[cfg(not(windows))]
fn signal_process_group(pgid: i32, kind: SignalKind) {
    #[cfg(unix)]
    if pgid > 0 {
        let sig = match kind {
            SignalKind::Term => libc::SIGTERM,
            SignalKind::Kill => libc::SIGKILL,
        };
        // SAFETY: negative pid targets only our child's process group.
        unsafe {
            libc::kill(-pgid, sig);
        }
    }
    #[cfg(not(unix))]
    let _ = (pgid, kind);
}

fn apply_env(cmd: &mut Command, plan: &LaunchPlan, extra_env: &[(&str, &str)]) {
    for key in plan.env_remove() {
        cmd.env_remove(key);
    }
    #[cfg(windows)]
    let existing = env::vars_os().map(|(key, _)| key);
    #[cfg(not(windows))]
    let existing = env::vars().map(|(key, _)| key);
    for existing_key in existing {
        #[cfg(windows)]
        let key = existing_key.to_string_lossy();
        #[cfg(windows)]
        let key = key.as_ref();
        #[cfg(not(windows))]
        let key = &existing_key;
        if plan
            .env_remove_prefixes()
            .iter()
            .any(|prefix| env_key_starts_with(key, prefix))
        {
            cmd.env_remove(existing_key);
        }
    }
    for (key, value) in plan.env_set() {
        cmd.env(key, value);
    }
    for (key, value) in extra_env {
        cmd.env(key, value);
    }
}

#[cfg(not(unix))]
fn build_plain_command(plan: &LaunchPlan, cwd: &Path, extra_env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(plan.program());
    cmd.args(plan.args()).current_dir(cwd);
    apply_env(&mut cmd, plan, extra_env);
    cmd
}

#[cfg(unix)]
fn create_cloexec_pipe() -> io::Result<(std::os::unix::io::RawFd, std::os::unix::io::RawFd)> {
    let mut fds = [-1; 2];
    #[cfg(target_os = "linux")]
    {
        // SAFETY: atomic close-on-exec pipe creation eliminates descriptor inheritance races.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((fds[0], fds[1]))
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: serialized by `PIPE_SPAWN_LOCK` on non-Linux Unix targets.
        // Darwin has no `pipe2` syscall; propagate any `fcntl` failure cleanly.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for fd in fds {
            if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
                let err = io::Error::last_os_error();
                unsafe {
                    libc::close(fds[0]);
                    libc::close(fds[1]);
                }
                return Err(err);
            }
        }
        Ok((fds[0], fds[1]))
    }
}

#[cfg(unix)]
fn build_unix_command(
    plan: &LaunchPlan,
    cwd: &Path,
    extra_env: &[(&str, &str)],
) -> Result<(Command, std::fs::File, std::fs::File)> {
    use std::os::unix::{io::FromRawFd, process::CommandExt};

    let (read_fd, write_fd) = create_cloexec_pipe()?;
    // SAFETY: both fds are freshly opened and owned here.
    let death_pipe_rx = unsafe { std::fs::File::from_raw_fd(read_fd) };
    let death_pipe_tx = unsafe { std::fs::File::from_raw_fd(write_fd) };

    // Watcher script: preserves exact argv via `exec "$@"` (compatible with
    // POSIX dash, which treats `--` in `exec --` as an executable name), keeps
    // stdin/stdout/stderr untouched, and kills the entire process group (-$$)
    // when the parent process dies (causing EOF on fd 3).
    // Note: we deliberately avoid Linux `PR_SET_PDEATHSIG` because it fires on
    // spawning *thread* exit rather than parent process exit (breaking children
    // spawned from async/blocking worker pools).
    const WATCHER_SCRIPT: &str = r#"({ trap '' TERM; read _ <&3; kill -TERM -$$ 2>/dev/null; sleep 2; kill -KILL -$$ 2>/dev/null; } </dev/null >/dev/null 2>&1 &); exec 3<&-; exec "$@""#;

    let mut cmd = Command::new("/bin/sh");
    cmd.arg("-c")
        .arg(WATCHER_SCRIPT)
        .arg("--")
        .arg(plan.program())
        .args(plan.args())
        .current_dir(cwd)
        .process_group(0);
    apply_env(&mut cmd, plan, extra_env);

    // SAFETY: only async-signal-safe syscalls inside pre_exec.
    unsafe {
        cmd.pre_exec(move || {
            if read_fd != 3 {
                if libc::dup2(read_fd, 3) < 0 {
                    return Err(io::Error::last_os_error());
                }
            } else if libc::fcntl(3, libc::F_SETFD, 0) < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }

    Ok((cmd, death_pipe_tx, death_pipe_rx))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::spec::{HarnessTransport, SCRUBBED_CLAUDE_ENV_VARS};
    #[cfg(unix)]
    use code_config::HarnessKind;
    #[cfg(unix)]
    use std::{
        io::{BufRead, BufReader, Write},
        path::PathBuf,
    };

    #[cfg(unix)]
    #[test]
    fn shutdown_kills_grandchild_in_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let plan = LaunchPlan::new(
            HarnessKind::Agy,
            HarnessTransport::Acp,
            PathBuf::from("/bin/sh"),
            vec!["-c".into(), "sleep 60 & echo $!; wait".into()],
        );
        let (mut proc, io) = HarnessProcess::spawn(&plan, dir.path(), &[], None).unwrap();
        let (_stdin, stdout) = io.into_parts();
        let mut stdout = BufReader::new(stdout);
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        let grandchild_pid: i32 = line.trim().parse().expect("grandchild pid");
        assert_eq!(unsafe { libc::kill(grandchild_pid, 0) }, 0);

        proc.kill_now();
        // The grandchild inherited stdout and never closes it, so the pipe reaches
        // EOF only once the kernel has torn that process down.
        let (eof_tx, eof_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = eof_tx.send(stdout.read_to_end(&mut Vec::new()));
        });
        eof_rx
            .recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|_| {
                panic!("grandchild process {grandchild_pid} survived process-group kill")
            })
            .unwrap();
    }

    /// The calling thread's entry in `/proc`, where the platform has one.
    #[cfg(unix)]
    fn current_thread_task() -> Option<PathBuf> {
        #[cfg(target_os = "linux")]
        // SAFETY: `gettid` has no preconditions.
        return Some(format!("/proc/self/task/{}", unsafe { libc::gettid() }).into());
        #[cfg(not(target_os = "linux"))]
        None
    }

    #[cfg(unix)]
    #[test]
    fn child_survives_spawning_thread_exit() {
        let dir = tempfile::tempdir().unwrap();
        let dir_path = dir.path().to_path_buf();
        let plan = LaunchPlan::new(
            HarnessKind::Agy,
            HarnessTransport::Acp,
            PathBuf::from("/bin/sh"),
            vec!["-c".into(), "echo ready; exec cat".into()],
        );
        let (spawner, (mut proc, io)) = std::thread::spawn(move || {
            (
                current_thread_task(),
                HarnessProcess::spawn(&plan, &dir_path, &[], None).unwrap(),
            )
        })
        .join()
        .unwrap();
        // `join` can return just before the kernel finishes the thread's exit. Its task
        // entry goes away only after any parent-death signal has been sent.
        while spawner.as_ref().is_some_and(|task| task.exists()) {
            std::thread::yield_now();
        }
        let (mut stdin, stdout) = io.into_parts();
        let mut stdout = BufReader::new(stdout);
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        // A round trip proves the child still runs after its spawning thread is gone.
        writeln!(stdin, "still alive").unwrap();
        line.clear();
        stdout.read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "still alive");
        assert!(
            proc.try_wait().unwrap().is_none(),
            "child died after spawning thread exited"
        );
        proc.kill_now();
    }

    #[test]
    fn stderr_drain_is_bounded_utf8_safe_and_redacts_split_relay_token() {
        let secret = RelayToken::new("tok_super_secret_value_12345".into());
        let mut buf = StderrBuffer::new(Some(secret.clone()));
        // Push incomplete prefix and verify snapshot withholds partial secret.
        buf.push(b"prefix tok_super_");
        assert!(!buf.text().contains("tok_super_"));
        buf.push(b"secret_value_12345");
        let filler = "é".repeat(MAX_STDERR_TAIL_BYTES);
        buf.push(filler.as_bytes());
        buf.push(b"tail tok_super_secret_value_12345 end");
        let text = buf.text();
        assert!(!text.contains("tok_super_secret_value_12345"));
        assert!(!text.contains("secret_value_12345"));
        assert!(text.contains("[redacted]"));
        assert!(!text.contains('\u{FFFD}'));
    }

    #[cfg(unix)]
    #[test]
    fn stderr_process_redacts_token() {
        let dir = tempfile::tempdir().unwrap();
        let secret = RelayToken::new("tok_super_secret_value_12345".into());
        let plan = LaunchPlan::new(
            HarnessKind::Claude,
            HarnessTransport::Acp,
            PathBuf::from("/bin/sh"),
            vec![
                "-c".into(),
                "printf 'leaked tok_super_secret_value_12345 here\\n' >&2".into(),
            ],
        )
        .with_removed_env(SCRUBBED_CLAUDE_ENV_VARS.iter().copied());
        let (mut proc, _io) = HarnessProcess::spawn(&plan, dir.path(), &[], Some(secret)).unwrap();
        let _ = proc.shutdown();
        let tail = proc.stderr_tail();
        assert!(tail.contains("[redacted]"), "tail was: {tail}");
        assert!(!tail.contains("tok_super_secret_value_12345"));
    }

    #[cfg(windows)]
    #[test]
    fn spawned_harness_runs_and_can_be_killed_on_windows() {
        use std::io::{BufRead, BufReader};

        let dir = tempfile::tempdir().unwrap();
        let plan = LaunchPlan::new_custom(
            "test",
            "cmd.exe".into(),
            ["/D", "/Q", "/C", "echo ready & set /P unused="]
                .into_iter()
                .map(str::to_owned)
                .collect(),
        );
        let (mut process, pipes) = HarnessProcess::spawn(&plan, dir.path(), &[], None).unwrap();
        let (_stdin, stdout) = pipes.into_parts();
        let mut line = String::new();
        BufReader::new(stdout).read_line(&mut line).unwrap();
        assert_eq!(line.trim(), "ready");
        assert!(process.try_wait().unwrap().is_none());
        process.kill_now();
        assert!(process.try_wait().unwrap().is_some());
    }
}
