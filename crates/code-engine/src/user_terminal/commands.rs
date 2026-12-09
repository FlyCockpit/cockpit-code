//! What a user terminal's shell tells the engine of its commands: their exit
//! statuses and whether each was the proposed command. The shell hook
//! (hook.bash, hook.zsh) compares inside the shell, so no command text leaves it.
use serde::Serialize;
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::{
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
};
use tokio::process::Command;

/// Only the last ones are reported.
const MAX: usize = 50;
#[cfg(unix)]
const PREFIX: &str = "terminal-";
const READ_CAP: u64 = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct CommandStatus {
    status: u8,
    #[serde(skip_serializing_if = "Option::is_none")]
    ran_proposed: Option<bool>,
}
/// A 0600 file in a 0700 directory of its own, deleted with this.
pub(super) struct StatusFile(tempfile::TempDir);
impl StatusFile {
    /// Those a crashed process left; only while no terminal is open.
    #[cfg(unix)]
    pub(super) fn remove_stale(session: &Path) {
        for entry in std::fs::read_dir(session).into_iter().flatten().flatten() {
            let ours = entry.file_name().to_string_lossy().starts_with(PREFIX);
            if ours && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    /// For the hook in `shell`.
    #[cfg(unix)]
    pub(super) fn create(session: &Path, shell: &mut Command) -> std::io::Result<Self> {
        let dir = tempfile::Builder::new()
            .prefix(PREFIX)
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(session)?;
        let file = Self(dir);
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(file.path())?;
        shell.env("COCKPIT_TERMINAL_STATUS", file.path());
        Ok(file)
    }
    #[cfg(windows)]
    pub(super) fn create(_: &Path, _: &mut Command) -> std::io::Result<Self> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "private terminals are unavailable on Windows",
        ))
    }
    fn path(&self) -> PathBuf {
        self.0.path().join("status")
    }
    /// Anything the hook does not write is skipped. `proposed`: there was a
    /// proposed command.
    pub(super) fn read(&self, proposed: bool) -> Vec<CommandStatus> {
        let mut text = String::new();
        #[cfg(unix)]
        let open = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(self.path());
        #[cfg(windows)]
        let open = crate::file_text::open_nofollow(&self.path());
        let read = open.and_then(|file| {
            if !file.metadata()?.is_file() {
                return Ok(());
            }
            let start = file.metadata()?.len().saturating_sub(READ_CAP);
            (&file).seek(SeekFrom::Start(start))?;
            let mut bytes = vec![];
            file.take(READ_CAP).read_to_end(&mut bytes)?;
            // A cut first line is no record or a status without its first digits.
            let skip = if start > 0 {
                1 + bytes.iter().position(|b| *b == b'\n').unwrap_or(0)
            } else {
                0
            };
            text = String::from_utf8_lossy(bytes.get(skip..).unwrap_or_default()).into_owned();
            Ok(())
        });
        if read.is_err() {
            return vec![];
        }
        let commands: Vec<_> = text
            .lines()
            .filter_map(|line| parse(line, proposed))
            .collect();
        commands[commands.len().saturating_sub(MAX)..].to_vec()
    }
}
fn parse(line: &str, proposed: bool) -> Option<CommandStatus> {
    let (status, ran) = line.split_once(' ')?;
    Some(CommandStatus {
        status: status.parse().ok()?,
        ran_proposed: match ran {
            "1" => Some(true),
            "0" => Some(false),
            "-" => None,
            _ => return None,
        }
        .filter(|_| proposed),
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn the_status_file_is_private_and_holds_only_statuses() {
        let session = tempfile::tempdir().unwrap();
        let file = StatusFile::create(session.path(), &mut Command::new("sh")).unwrap();
        let path = file.path();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().mode() & 0o7777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert!(file.read(true).is_empty());
        std::fs::write(
            &path,
            "0 1\nsecret\n256 0\n7 0\n1 2\n\n3 -\n-1 0\n0 1 secret\n",
        )
        .unwrap();
        assert_eq!(
            serde_json::to_string(&file.read(true)).unwrap(),
            r#"[{"status":0,"ranProposed":true},{"status":7,"ranProposed":false},{"status":3}]"#
        );
        assert_eq!(file.read(false)[0].ran_proposed, None);
        for many in [60, 100_000] {
            std::fs::write(&path, "0 0\n".repeat(many) + "109 1\n").unwrap();
            let read = file.read(true);
            assert_eq!((read.len(), read[49].status), (50, 109));
        }
        StatusFile::remove_stale(session.path());
        assert!(!path.exists());
        let file = StatusFile::create(session.path(), &mut Command::new("sh")).unwrap();
        let path = file.path();
        // A replaced file is not followed or waited for.
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", &path).unwrap();
        assert!(file.read(true).is_empty());
        std::fs::remove_file(&path).unwrap();
        let fifo = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        assert!(file.read(true).is_empty());
        drop(file);
        assert_eq!(std::fs::read_dir(session.path()).unwrap().count(), 0);
    }
}
