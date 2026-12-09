//! Local-only Windows filesystem access. Path resolution never asks the OS
//! to follow an untrusted reparse point or reach a remote filesystem.
use super::is_normal_name;
use std::{
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr::{null, null_mut},
};
use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_IF,
            FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
        },
    },
    Win32::{
        Foundation::{
            OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError, UNICODE_STRING,
        },
        Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
            FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE,
            FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FILE_TYPE_DISK, GetFileType,
            GetFinalPathNameByHandleW, QueryDosDeviceW, SYNCHRONIZE,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE;

fn unsupported() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "expected a local Windows filesystem path without reparse points",
    )
}

/// Check the syntax before joining or passing any user-supplied path to the OS.
pub fn validate(path: &Path) -> io::Result<()> {
    if (path.has_root() && !path.is_absolute())
        || path.components().any(|part| match part {
            Component::Prefix(prefix) => {
                !path.is_absolute()
                    || !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
            }
            Component::Normal(name) => !is_normal_name(name),
            _ => false,
        })
    {
        return Err(unsupported());
    }
    Ok(())
}

fn drive_and_parts(path: &Path) -> io::Result<(u8, Vec<&OsStr>)> {
    validate(path)?;
    let mut parts = path.components();
    let drive = match parts.next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(drive) | Prefix::VerbatimDisk(drive) => drive,
            _ => return Err(unsupported()),
        },
        _ => return Err(unsupported()),
    };
    let mut names = Vec::new();
    for part in parts {
        match part {
            Component::Normal(name) => names.push(name),
            Component::ParentDir => {
                names.pop();
            }
            _ => {}
        }
    }
    Ok((drive, names))
}

fn open_drive(drive: u8) -> io::Result<File> {
    open_drive_with(drive, FILE_TRAVERSE)
}

fn open_drive_with(drive: u8, access: u32) -> io::Result<File> {
    let name = [u16::from(drive), b':' as u16, 0];
    let mut destination = [0u16; 1024];
    // SAFETY: the input is a NUL-terminated drive name, and the returned
    // target is obtained from the local DOS-device namespace.
    let len = unsafe {
        QueryDosDeviceW(
            name.as_ptr(),
            destination.as_mut_ptr(),
            destination.len() as u32,
        )
    };
    if len == 0 {
        return Err(io::Error::last_os_error());
    }
    let end = destination
        .iter()
        .position(|unit| *unit == 0)
        .ok_or_else(unsupported)?;
    let target = String::from_utf16_lossy(&destination[..end]);
    let physical = target
        .strip_prefix(r"\Device\HarddiskVolume")
        .or_else(|| target.strip_prefix(r"\Device\CdRom"))
        .is_some_and(|suffix| {
            !suffix.is_empty() && suffix.bytes().all(|byte| byte.is_ascii_digit())
        });
    if !physical {
        return Err(unsupported());
    }
    // Use the checked target itself. A subsequent change of the drive
    // mapping cannot send this open to a remote path.
    let path = format!(r"\\?\GLOBALROOT{target}\");
    let file = OpenOptions::new()
        .access_mode(access | FILE_READ_ATTRIBUTES | SYNCHRONIZE)
        .share_mode(SHARE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    check_disk(&file)?;
    Ok(file)
}

#[derive(Clone, Copy)]
enum Kind {
    Directory,
    ListDirectory,
    CreateDirectory,
    ReadableFile,
    Metadata,
}

fn open_at(parent: &File, name: &OsStr, kind: Kind) -> io::Result<File> {
    if !is_normal_name(name) {
        return Err(unsupported());
    }
    let mut wide: Vec<u16> = name.encode_wide().collect();
    let size = u16::try_from(wide.len().saturating_mul(2)).map_err(|_| unsupported())?;
    let name = UNICODE_STRING {
        Length: size,
        MaximumLength: size,
        Buffer: wide.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        ..Default::default()
    };
    let (access, required_type, share, disposition) = match kind {
        Kind::Directory => (FILE_TRAVERSE, FILE_DIRECTORY_FILE, SHARE, FILE_OPEN),
        Kind::ListDirectory => (FILE_LIST_DIRECTORY, FILE_DIRECTORY_FILE, SHARE, FILE_OPEN),
        Kind::CreateDirectory => (FILE_TRAVERSE, FILE_DIRECTORY_FILE, SHARE, FILE_OPEN_IF),
        Kind::ReadableFile => (
            FILE_READ_DATA,
            FILE_NON_DIRECTORY_FILE,
            SHARE | FILE_SHARE_DELETE,
            FILE_OPEN,
        ),
        Kind::Metadata => (0, 0, SHARE, FILE_OPEN),
    };
    let mut handle = null_mut();
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: parent, name, attributes and output storage are live, and the
    // requested open is synchronous.
    let result = unsafe {
        NtCreateFile(
            &mut handle,
            access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &attributes,
            &mut status,
            null(),
            0,
            share,
            disposition,
            required_type | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        )
    };
    if result < 0 {
        // SAFETY: RtlNtStatusToDosError accepts any NTSTATUS value.
        let error = unsafe { RtlNtStatusToDosError(result) };
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    // SAFETY: a successful open transfers ownership of the new handle.
    let file = unsafe { File::from_raw_handle(handle) };
    check_disk(&file)?;
    Ok(file)
}

fn check_disk(file: &File) -> io::Result<()> {
    // SAFETY: the handle is live.
    if unsafe { GetFileType(file.as_raw_handle()) } != FILE_TYPE_DISK
        || file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(unsupported());
    }
    Ok(())
}

/// The normalized name of a live, opened file.
pub fn opened_path(file: &File) -> Option<PathBuf> {
    let mut buffer = vec![0u16; 256];
    loop {
        // SAFETY: the handle and the entire writable buffer are live.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                file.as_raw_handle(),
                buffer.as_mut_ptr(),
                buffer.len() as u32,
                0,
            )
        } as usize;
        if len == 0 {
            return None;
        }
        if len < buffer.len() {
            return Some(PathBuf::from(OsString::from_wide(&buffer[..len])));
        }
        buffer.resize(len + 1, 0);
    }
}

fn current_path(file: &File) -> io::Result<PathBuf> {
    let path = opened_path(file).ok_or_else(unsupported)?;
    validate(&path)?;
    Ok(path)
}

/// Resolve existing components without following a reparse point. For a
/// missing component, keep the checked parent's name and append the rest.
pub fn resolve(path: &Path) -> io::Result<(PathBuf, bool)> {
    let (drive, names) = drive_and_parts(path)?;
    let mut opened = vec![open_drive(drive)?];
    for (index, name) in names.iter().enumerate() {
        let parent = opened.last().unwrap();
        let kind = if index + 1 == names.len() {
            Kind::Metadata
        } else {
            Kind::Directory
        };
        match open_at(parent, name, kind) {
            Ok(file) => opened.push(file),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok((
                    current_path(parent)?.join(names[index..].iter().collect::<PathBuf>()),
                    false,
                ));
            }
            Err(error) => return Err(error),
        }
    }
    Ok((current_path(opened.last().unwrap())?, true))
}

/// Hold every existing directory in a path open without delete sharing.
pub fn pin_directories(path: &Path) -> io::Result<Vec<File>> {
    directories(path, Kind::Directory)
}

/// Create missing parents without following links and retain the local chain.
pub fn ensure_directories(path: &Path) -> io::Result<Vec<File>> {
    directories(path, Kind::CreateDirectory)
}

fn directories(path: &Path, kind: Kind) -> io::Result<Vec<File>> {
    let (drive, names) = drive_and_parts(path)?;
    let mut opened = vec![open_drive(drive)?];
    for name in names {
        opened.push(open_at(opened.last().unwrap(), name, kind)?);
    }
    Ok(opened)
}

fn open_path(path: &Path, kind: Kind) -> io::Result<File> {
    validate(path)?;
    let path = std::path::absolute(path)?;
    let (drive, names) = drive_and_parts(&path)?;
    let Some((name, parents)) = names.split_last() else {
        return match kind {
            Kind::ListDirectory => open_drive_with(drive, FILE_LIST_DIRECTORY),
            Kind::ReadableFile => Err(unsupported()),
            _ => open_drive(drive),
        };
    };
    let mut opened = vec![open_drive(drive)?];
    for parent in parents {
        opened.push(open_at(opened.last().unwrap(), parent, Kind::Directory)?);
    }
    open_at(opened.last().unwrap(), name, kind)
}

pub(super) fn open_directory(path: &Path) -> io::Result<File> {
    open_path(path, Kind::ListDirectory)
}

/// Obtain metadata without following reparse points.
pub fn metadata(path: &Path) -> io::Result<std::fs::Metadata> {
    open_path(path, Kind::Metadata)?.metadata()
}

/// Open a regular local file without following reparse points.
pub fn open_file(path: &Path) -> io::Result<File> {
    open_path(path, Kind::ReadableFile)
}

/// Open the requested leaf relative to a retained root. No absolute path is
/// consulted after authorization.
pub fn open_beneath(root: &File, parts: &[String]) -> io::Result<File> {
    let (name, parents) = parts.split_last().ok_or_else(unsupported)?;
    let mut directories = Vec::with_capacity(parents.len());
    for parent in parents {
        directories.push(open_at(
            directories.last().unwrap_or(root),
            OsStr::new(parent),
            Kind::Directory,
        )?);
    }
    open_at(
        directories.last().unwrap_or(root),
        OsStr::new(name),
        Kind::ReadableFile,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_remote_path_syntax_before_any_drive_lookup() {
        for path in [
            r"\\server\share\file",
            r"\\?\UNC\server\share\file",
            r"\\.\C:\file",
            r"C:file",
            r"\file",
        ] {
            assert_eq!(
                resolve(Path::new(path)).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
        }
    }
}
