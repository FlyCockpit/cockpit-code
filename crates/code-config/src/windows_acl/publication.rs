//! Same-directory publication using a synchronous staging handle.
use super::Security;
use crate::windows_path;
use std::{
    ffi::OsStr,
    fs::File,
    io,
    os::windows::{
        ffi::OsStrExt,
        fs::MetadataExt,
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Path, PathBuf},
    ptr::{null, null_mut},
    sync::atomic::{AtomicU64, Ordering},
};
use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_CREATE, FILE_DISPOSITION_INFORMATION, FILE_NON_DIRECTORY_FILE, FILE_OPEN,
            FILE_OPEN_REPARSE_POINT, FILE_RENAME_INFORMATION, FILE_RENAME_INFORMATION_0,
            FILE_RENAME_POSIX_SEMANTICS, FILE_RENAME_REPLACE_IF_EXISTS,
            FILE_SYNCHRONOUS_IO_NONALERT, FILE_WRITE_THROUGH, FileDispositionInformation,
            FileRenameInformationEx, NtCreateFile, NtSetInformationFile,
        },
    },
    Win32::{
        Foundation::{
            ERROR_HANDLE_EOF, GENERIC_WRITE, NTSTATUS, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE,
            RtlNtStatusToDosError, UNICODE_STRING,
        },
        Security::PSECURITY_DESCRIPTOR,
        Storage::FileSystem::{
            DELETE, FILE_ATTRIBUTE_ENCRYPTED, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
            FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FILE_STANDARD_INFO, FILE_STREAM_INFO, FILE_WRITE_DATA, FileIdInfo,
            FileStandardInfo, FileStreamInfo, GetFileInformationByHandleEx,
            GetVolumeInformationByHandleW, READ_CONTROL, SYNCHRONIZE,
        },
        System::IO::IO_STATUS_BLOCK,
    },
};

/// A checked local directory chain and the single destination name within it.
pub struct Destination {
    path: PathBuf,
    parents: Vec<File>,
}

/// The original file and its access policy before staging.
pub struct Original {
    file: File,
    security: Security,
}

impl Original {
    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn into_security(self) -> Security {
        self.security
    }
}

impl Destination {
    pub fn new(path: &Path, create_parents: bool) -> io::Result<Self> {
        windows_path::validate(path)?;
        let path = std::path::absolute(path)?;
        let parent = path.parent().ok_or_else(invalid_name)?;
        leaf(&path)?;
        let parents = if create_parents {
            windows_path::ensure_directories(parent)?
        } else {
            windows_path::pin_directories(parent)?
        };
        let dest = Self { path, parents };
        let mut flags = 0;
        // SAFETY: the directory handle is live, flags is writable and all other outputs are optional.
        if unsafe {
            GetVolumeInformationByHandleW(
                dest.parent().as_raw_handle(),
                null_mut(),
                0,
                null_mut(),
                null_mut(),
                &mut flags,
                null_mut(),
                0,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        const FILE_PERSISTENT_ACLS: u32 = 0x0000_0008;
        if flags & FILE_PERSISTENT_ACLS == 0 {
            return Err(io::Error::other(
                "publication requires a volume that enforces Windows access lists",
            ));
        }
        Ok(dest)
    }

    fn parent(&self) -> &File {
        self.parents.last().expect("pinned drive root")
    }

    /// Hold the original open across staging, excluding new write and delete opens.
    /// Config rewrites also require permission to write the original.
    pub fn capture(&self, require_write: bool) -> io::Result<Option<Original>> {
        let access =
            FILE_READ_DATA | READ_CONTROL | if require_write { FILE_WRITE_DATA } else { 0 };
        let file = match self.open(leaf(&self.path)?, Open::existing(access, FILE_SHARE_READ)) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        check_file(&file)?;
        if file.metadata()?.permissions().readonly() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "the file is read-only",
            ));
        }
        let security = Security::read(&file)?;
        Ok(Some(Original { file, security }))
    }

    /// Create with the applicable descriptor before exposing any content.
    /// Guidance restoration may supply the previously captured baseline policy.
    pub fn stage(
        self,
        original: Option<Original>,
        policy: Option<&Security>,
    ) -> io::Result<StagedFile> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        if let (Some(policy), Some(original)) = (policy, &original) {
            policy.verify_policy(&original.security).map_err(|error| {
                io::Error::other(format!(
                    "cannot replace guidance after its access policy changed: {error}"
                ))
            })?;
        }
        let policy = policy.or_else(|| original.as_ref().map(|original| &original.security));
        let descriptor = policy.map_or(null_mut(), |policy| policy.descriptor);
        for _ in 0..64 {
            let name = format!(
                ".cockpit-stage-{}-{:x}.tmp",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            );
            let file = match self.open(
                OsStr::new(&name),
                Open {
                    access: GENERIC_WRITE | READ_CONTROL | DELETE,
                    share: FILE_SHARE_READ,
                    disposition: FILE_CREATE,
                    options: FILE_WRITE_THROUGH,
                    descriptor,
                },
            ) {
                Ok(file) => file,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            };
            // Install the cleanup guard before any fallible inspection.
            let mut stage = StagedFile {
                path: self.path.with_file_name(name),
                destination: self,
                original: None,
                security: None,
                file,
                published: false,
            };
            check_file(&stage.file)?;
            let actual = Security::read(&stage.file)?;
            if let Some(policy) = policy {
                policy.verify_policy(&actual)?;
            }
            stage.security = Some(actual);
            stage.original = original;
            return Ok(stage);
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "could not reserve a staging name",
        ))
    }

    /// Remove the opened entry itself, without a second lookup by pathname.
    pub fn remove(self) -> io::Result<()> {
        match self.open(leaf(&self.path)?, Open::existing(DELETE, FILE_SHARE_READ)) {
            Ok(file) => {
                check_file(&file)?;
                disposition(&file)
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn open(&self, name: &OsStr, mode: Open) -> io::Result<File> {
        let mut wide: Vec<u16> = name.encode_wide().collect();
        let size = u16::try_from(wide.len() * size_of::<u16>()).map_err(|_| invalid_name())?;
        let name = UNICODE_STRING {
            Length: size,
            MaximumLength: size,
            Buffer: wide.as_mut_ptr(),
        };
        let attributes = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: self.parent().as_raw_handle(),
            ObjectName: &name,
            Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
            SecurityDescriptor: mode.descriptor.cast(),
            ..Default::default()
        };
        let mut handle = null_mut();
        let mut status = IO_STATUS_BLOCK::default();
        // SAFETY: the parent, descriptor, name and writable outputs are valid for the synchronous call.
        nt_result(unsafe {
            NtCreateFile(
                &mut handle,
                mode.access | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                &attributes,
                &mut status,
                null(),
                FILE_ATTRIBUTE_NORMAL,
                mode.share,
                mode.disposition,
                FILE_NON_DIRECTORY_FILE
                    | FILE_OPEN_REPARSE_POINT
                    | FILE_SYNCHRONOUS_IO_NONALERT
                    | mode.options,
                null(),
                0,
            )
        })?;
        // SAFETY: a successful NtCreateFile transfers ownership of the handle.
        Ok(unsafe { File::from_raw_handle(handle) })
    }
}

struct Open {
    access: u32,
    share: u32,
    disposition: u32,
    options: u32,
    descriptor: PSECURITY_DESCRIPTOR,
}

impl Open {
    fn existing(access: u32, share: u32) -> Self {
        Self {
            access,
            share,
            disposition: FILE_OPEN,
            options: 0,
            descriptor: null_mut(),
        }
    }
}

/// A staged file whose deletion and publication both act on its owned handle.
pub struct StagedFile {
    path: PathBuf,
    destination: Destination,
    original: Option<Original>,
    security: Option<Security>,
    file: File,
    published: bool,
}

impl StagedFile {
    /// For reporting and suppressing subscription events for the temporary name.
    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn as_file(&self) -> &File {
        &self.file
    }

    pub fn publish(mut self) -> io::Result<()> {
        self.file.sync_all()?;
        let name = leaf(&self.destination.path)?;
        check_file(&self.file)?;
        self.security
            .as_ref()
            .expect("verified staging policy")
            .verify_replacement(&self.file)?;
        let original = self.original.take();
        let replace = original.is_some();
        let _current = if let Some(original) = &original {
            let current = self.destination.open(
                name,
                Open::existing(
                    READ_CONTROL,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                ),
            )?;
            check_file(&current)?;
            if identity(&current)? != identity(&original.file)? {
                return Err(io::Error::other(
                    "file changed during staging; retry the operation",
                ));
            }
            if current.metadata()?.permissions().readonly() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "the file is read-only",
                ));
            }
            original
                .security
                .verify_replacement(&current)
                .map_err(|error| {
                    io::Error::other(format!(
                        "file access policy changed during staging: {error}"
                    ))
                })?;
            Some(current)
        } else {
            None
        };
        // POSIX-style replacement requires existing data handles to permit
        // delete sharing. Release our restrictive handle only after checking
        // the name, and retain the verified share-delete handle through rename.
        drop(original);
        rename(&self.file, self.destination.parent(), name, replace)?;
        self.published = true;
        // Flush the renamed file's metadata as well as its data. A failure here
        // leaves the published file in place, with durability unconfirmed.
        self.file.sync_all().map_err(|error| {
            io::Error::other(format!(
                "file was published but its final flush failed: {error}"
            ))
        })
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if !self.published {
            let _ = disposition(&self.file);
        }
    }
}

fn invalid_name() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "expected a local Windows filename",
    )
}

fn leaf(path: &Path) -> io::Result<&OsStr> {
    path.file_name()
        .filter(|name| windows_path::is_normal_name(name))
        .ok_or_else(invalid_name)
}

fn check_file(file: &File) -> io::Result<()> {
    let metadata = file.metadata()?;
    let mut info = FILE_STANDARD_INFO::default();
    // SAFETY: the live handle and writable FILE_STANDARD_INFO are valid.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    if !metadata.is_file()
        || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || info.NumberOfLinks != 1
        || info.DeletePending != 0
    {
        return Err(io::Error::other(
            "publication requires a regular file with one name",
        ));
    }
    if metadata.file_attributes() & FILE_ATTRIBUTE_ENCRYPTED != 0 {
        return Err(io::Error::other(
            "publication cannot preserve Windows file encryption",
        ));
    }
    check_streams(file)
}

fn check_streams(file: &File) -> io::Result<()> {
    const DEFAULT_STREAM: &str = "::$DATA";
    let mut buffer = [0u64; 512];
    // SAFETY: the live handle and aligned output buffer cover the full query.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStreamInfo,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_HANDLE_EOF as i32) {
            Ok(())
        } else {
            Err(error)
        };
    }
    let info = buffer.as_ptr().cast::<FILE_STREAM_INFO>();
    // SAFETY: the fields and seven UTF-16 units fit the initialized buffer.
    // Only read the name after confirming its reported size.
    let only_default = unsafe {
        (*info).NextEntryOffset == 0
            && (*info).StreamNameLength as usize == DEFAULT_STREAM.len() * size_of::<u16>()
            && std::slice::from_raw_parts(
                (&raw const (*info).StreamName).cast::<u16>(),
                DEFAULT_STREAM.len(),
            )
            .iter()
            .copied()
            .eq(DEFAULT_STREAM.encode_utf16())
    };
    if !only_default {
        return Err(io::Error::other(
            "publication cannot preserve Windows named data streams",
        ));
    }
    Ok(())
}

fn identity(file: &File) -> io::Result<(u64, [u8; 16])> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the live handle and writable FILE_ID_INFO are valid.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((info.VolumeSerialNumber, info.FileId.Identifier))
}

fn rename(file: &File, parent: &File, name: &OsStr, replace: bool) -> io::Result<()> {
    let name: Vec<u16> = name.encode_wide().collect();
    let bytes = name.len() * size_of::<u16>();
    let len = size_of::<FILE_RENAME_INFORMATION>() + bytes;
    // Allocate aligned, initialized storage for the header and trailing UTF-16 name.
    let mut buffer = vec![0usize; len.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFORMATION>();
    let flags = if replace {
        FILE_RENAME_REPLACE_IF_EXISTS | FILE_RENAME_POSIX_SEMANTICS
    } else {
        0
    };
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: the allocated storage fits the header and the name. Both
    // handles remain live until the synchronous operation returns.
    nt_result(unsafe {
        (*info).Anonymous = FILE_RENAME_INFORMATION_0 { Flags: flags };
        (*info).RootDirectory = parent.as_raw_handle();
        (*info).FileNameLength = bytes as u32;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            (&raw mut (*info).FileName).cast::<u16>(),
            name.len(),
        );
        NtSetInformationFile(
            file.as_raw_handle(),
            &mut status,
            info.cast(),
            len as u32,
            FileRenameInformationEx,
        )
    })
}

fn disposition(file: &File) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFORMATION { DeleteFile: 1 };
    let mut status = IO_STATUS_BLOCK::default();
    // SAFETY: the handle and both information buffers are valid for the synchronous call.
    nt_result(unsafe {
        NtSetInformationFile(
            file.as_raw_handle(),
            &mut status,
            (&raw const info).cast(),
            size_of_val(&info) as u32,
            FileDispositionInformation,
        )
    })
}

fn nt_result(status: NTSTATUS) -> io::Result<()> {
    if status < 0 {
        // SAFETY: the translator accepts any NTSTATUS.
        Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(status) } as i32,
        ))
    } else {
        Ok(())
    }
}
