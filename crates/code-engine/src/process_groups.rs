//! Registry of the live child process groups this process owns.
//!
//! Tool, provider, terminal, LSP and MCP children run in their own process
//! groups, so a terminal interrupt does not reach them and their `Drop` guards
//! are what normally kill them. A forced exit (`std::process::exit`) skips every
//! destructor, so the CLI calls [`kill_all`] first.

#[cfg(unix)]
use std::collections::BTreeSet;
use std::io;
#[cfg(unix)]
use std::sync::Mutex;

#[cfg(unix)]
static GROUPS: Mutex<BTreeSet<i32>> = Mutex::new(BTreeSet::new());

#[cfg(unix)]
fn groups() -> std::sync::MutexGuard<'static, BTreeSet<i32>> {
    GROUPS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Records a live process group id (the group leader's pid).
#[cfg(unix)]
pub(crate) fn track(pgid: i32) {
    if pgid > 0 {
        groups().insert(pgid);
    }
}

/// Forgets a process group once its owner has killed or reaped it.
#[cfg(unix)]
pub(crate) fn forget(pgid: i32) {
    groups().remove(&pgid);
}

/// Sends SIGKILL to every tracked process group. Call this immediately before a
/// forced exit; ordinary shutdown relies on the owners' `Drop` guards.
///
/// The registry lock is held while signalling, so no owner can forget its group
/// halfway through. A group whose leader was already reaped carries the same
/// pid-reuse caveat as the owner's own `Drop` guard, which also kills by group id.
pub fn kill_all() {
    #[cfg(unix)]
    {
        let mut tracked = groups();
        signal_groups(&tracked, libc::SIGKILL);
        tracked.clear();
    }
    #[cfg(windows)]
    crate::windows_process::kill_all();
}

#[cfg(unix)]
fn signal_groups(groups: &BTreeSet<i32>, signal: i32) {
    for &pgid in groups {
        // SAFETY: kill(2) with a negative pid only signals that process group.
        unsafe { libc::kill(-pgid, signal) };
    }
}

/// The lifetime of the subprocess tree, including descendants after the
/// leader exits. A PTY command creates its own group while opening the PTY.
pub(crate) struct ProcessGroup {
    #[cfg(unix)]
    pid: i32,
    #[cfg(windows)]
    job: crate::windows_process::Job,
}

/// Makes password and login prompts of `command` (sudo, ssh, git) fail at once
/// instead of waiting for a person. Without a PTY it also gets a session of its
/// own, so nothing it starts can open Cockpit Code's terminal as `/dev/tty`.
/// Returns whether [`ProcessGroup::spawn`] must still give it a new group.
pub(crate) fn refuse_prompts(command: &mut tokio::process::Command, pty: bool) -> bool {
    command.env("GIT_TERMINAL_PROMPT", "0");
    #[cfg(unix)]
    {
        command.env("SSH_ASKPASS_REQUIRE", "force");
        // An inherited helper could open a window and wait there. Where this
        // path does not exist, starting it fails, which refuses as well.
        for askpass in ["GIT_ASKPASS", "SSH_ASKPASS", "SUDO_ASKPASS"] {
            command.env(askpass, "/bin/false");
        }
        if !pty {
            // SAFETY: setsid is async-signal-safe.
            unsafe {
                command.pre_exec(|| match libc::setsid() {
                    -1 => Err(io::Error::last_os_error()),
                    _ => Ok(()),
                });
            }
        }
        // The new session leads its group; a leader cannot start a session.
        false
    }
    #[cfg(windows)]
    !pty
}

impl ProcessGroup {
    /// Without `new_group` the command must make its own while starting.
    pub(crate) fn spawn(
        command: &mut tokio::process::Command,
        new_group: bool,
    ) -> io::Result<(tokio::process::Child, Self)> {
        #[cfg(unix)]
        {
            if new_group {
                command.process_group(0);
            }
            let child = command.spawn()?;
            let pid = child
                .id()
                .ok_or_else(|| io::Error::other("missing child pid"))? as i32;
            track(pid);
            Ok((child, Self { pid }))
        }
        #[cfg(windows)]
        {
            if !new_group {
                return Err(io::Error::new(
                    io::ErrorKind::Unsupported,
                    "PTY process groups are unavailable on Windows",
                ));
            }
            let (child, job) = crate::windows_process::Job::spawn(command)?;
            Ok((child, Self { job }))
        }
    }

    #[cfg(unix)]
    fn signal(&self, signal: i32) {
        // SAFETY: pid is a child group leader created by this process.
        unsafe { libc::kill(-self.pid, signal) };
    }

    pub(crate) fn interrupt(&self) {
        #[cfg(unix)]
        self.signal(libc::SIGINT);
        #[cfg(windows)]
        self.kill();
    }

    pub(crate) fn hangup(&self) {
        #[cfg(unix)]
        self.signal(libc::SIGHUP);
        #[cfg(windows)]
        self.kill();
    }

    #[cfg(unix)]
    pub(crate) fn is_alive(&self) -> bool {
        // SAFETY: signal zero only checks the named process group.
        unsafe { libc::kill(-self.pid, 0) == 0 }
    }

    pub(crate) fn kill(&self) {
        #[cfg(unix)]
        self.signal(libc::SIGKILL);
        #[cfg(windows)]
        self.job.terminate();
    }
}

#[cfg(unix)]
impl Drop for ProcessGroup {
    fn drop(&mut self) {
        self.kill();
        forget(self.pid);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn tracks_and_forgets_groups() {
        track(i32::MAX - 7);
        assert!(groups().contains(&(i32::MAX - 7)));
        forget(i32::MAX - 7);
        assert!(!groups().contains(&(i32::MAX - 7)));
        track(0);
        track(-3);
        assert!(!groups().contains(&0) && !groups().contains(&-3));
    }

    // Exercises the signalling path on a local set: calling the process-wide
    // `kill_all` here would kill children owned by tests running in parallel.
    #[cfg(unix)]
    #[test]
    fn signal_groups_kills_each_group() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = child.id() as i32;
        signal_groups(&BTreeSet::from([pgid]), libc::SIGKILL);
        assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
    }
}
