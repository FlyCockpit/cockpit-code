use std::{
    fs::{File, Metadata, OpenOptions},
    io::{self, ErrorKind, Read},
    os::windows::{
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::Path,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_ID_INFO, FILE_SHARE_READ, FILE_SHARE_WRITE, FileIdInfo, GetFileInformationByHandleEx,
};

pub(crate) fn open_directory(path: &Path) -> io::Result<File> {
    let directory = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let meta = directory.metadata()?;
    if meta.is_dir() && !is_reparse_point(&meta) {
        Ok(directory)
    } else {
        Err(io::Error::new(
            ErrorKind::InvalidData,
            "expected a directory without reparse points",
        ))
    }
}

pub(crate) fn open_plain_file(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::from(ErrorKind::InvalidInput))?;
    let _directory = open_directory(parent)?;
    let file = options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    if is_plain_file(&file.metadata()?) {
        Ok(file)
    } else {
        Err(io::Error::new(
            ErrorKind::InvalidData,
            "expected a regular file without reparse points",
        ))
    }
}

pub(crate) fn open_lock(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    // Keep the lock file at the same path until the guard closes its handle.
    open_plain_file(path, options.share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE))
}

fn is_reparse_point(meta: &Metadata) -> bool {
    meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
}

pub(crate) fn is_plain_file(meta: &Metadata) -> bool {
    meta.is_file() && !is_reparse_point(meta)
}

pub(crate) fn read_plain_file(path: &Path) -> io::Result<Vec<u8>> {
    let mut file = open_plain_file(path, OpenOptions::new().read(true))?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn file_id(file: &File) -> io::Result<(u64, [u8; 16])> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the handle remains open, and info is a writable FILE_ID_INFO.
    let success = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            std::ptr::from_mut(&mut info).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, os::windows::fs::symlink_dir};
    use windows_sys::Win32::Foundation::ERROR_PRIVILEGE_NOT_HELD;

    #[test]
    fn opening_a_provider_directory_refuses_a_reparse_point() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("directory");
        let link = temp.path().join("link");
        fs::create_dir(&directory).unwrap();
        fs::write(directory.join("existing.json"), b"existing").unwrap();
        if let Err(error) = symlink_dir(&directory, &link) {
            if error.raw_os_error() == Some(ERROR_PRIVILEGE_NOT_HELD as i32) {
                return;
            }
            panic!("could not create the test symlink: {error}");
        }
        assert!(open_directory(&link).is_err());
        assert!(read_plain_file(&link.join("existing.json")).is_err());
    }
}
