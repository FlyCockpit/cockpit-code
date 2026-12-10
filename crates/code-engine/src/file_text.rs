//! Bounded UTF-8 reads of regular files, without waiting for a FIFO writer.
#[cfg(unix)]
use std::path::Path;
use std::{fs::File, io::Read};

#[cfg(unix)]
pub(crate) fn open(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

#[cfg(windows)]
pub(crate) use crate::windows_fs::open;

#[cfg(unix)]
pub(crate) fn open_nofollow(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
}

#[cfg(windows)]
pub(crate) use crate::windows_fs::open_nofollow;

pub(crate) fn read_opened(file: File, cap: usize) -> std::io::Result<String> {
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("expected a regular file"));
    }
    let mut raw = Vec::new();
    file.take(cap as u64 + 1).read_to_end(&mut raw)?;
    if raw.len() > cap {
        return Err(std::io::Error::new(
            std::io::ErrorKind::FileTooLarge,
            "file exceeds size limit",
        ));
    }
    String::from_utf8(raw).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[cfg(all(test, unix))]
mod tests {
    #[test]
    fn file_text_read_refuses_fifo_promptly_and_enforces_cap() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let fifo = dir.path().join("fifo");
        let cpath = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(super::open(&fifo).and_then(|f| super::read_opened(f, 4)));
        });
        assert!(
            rx.recv_timeout(std::time::Duration::from_secs(1))
                .expect("file_text::read_opened blocked on FIFO")
                .is_err()
        );
        let path = dir.path().join("regular");
        std::fs::write(&path, "1234").unwrap();
        assert_eq!(
            super::read_opened(super::open(&path).unwrap(), 4).unwrap(),
            "1234"
        );
        std::fs::write(&path, "12345").unwrap();
        assert_eq!(
            super::read_opened(super::open(&path).unwrap(), 4)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::FileTooLarge
        );
    }
}
