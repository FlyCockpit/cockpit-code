//! Handle-based filesystem checks and owner-only directories on Windows.
use std::{
    fs::{File, OpenOptions},
    io,
    os::windows::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
    path::Path,
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{INVALID_HANDLE_VALUE, LocalFree},
    Security::{
        ACL,
        Authorization::{
            ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
            GetSecurityInfo, SE_FILE_OBJECT,
        },
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetSecurityDescriptorControl,
        GetSecurityDescriptorDacl, GetTokenInformation, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    },
    Storage::FileSystem::{
        CreateDirectoryW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_STANDARD_INFO, FileIdInfo, FileStandardInfo, GetFileInformationByHandleEx,
        READ_CONTROL, ReOpenFile,
    },
    System::Threading::{GetCurrentProcess, OpenProcessToken},
};

pub(crate) use code_config::windows_path::open_file as open;
pub(crate) use code_config::windows_path::open_file as open_nofollow;

pub(crate) fn open_directory(path: &Path) -> io::Result<File> {
    code_config::windows_path::pin_directories(path)?
        .pop()
        .ok_or_else(|| io::Error::other("missing directory handle"))
}

pub(crate) fn lock_options(options: &mut OpenOptions) {
    options
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE);
}

pub(crate) fn check_lock(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
        || hard_links(file)? != 1
    {
        return Err(io::Error::other(
            "expected a regular lock file with one name",
        ));
    }
    Ok(())
}

pub(crate) fn identity(file: &File) -> io::Result<(u64, u128)> {
    let mut info = FILE_ID_INFO::default();
    // SAFETY: FileIdInfo writes a FILE_ID_INFO to the initialized buffer.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok((
        info.VolumeSerialNumber,
        u128::from_le_bytes(info.FileId.Identifier),
    ))
}

pub(crate) fn hard_links(file: &File) -> io::Result<u32> {
    let mut info = FILE_STANDARD_INFO::default();
    // SAFETY: FileStandardInfo writes a FILE_STANDARD_INFO to the initialized buffer.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&raw mut info).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(info.NumberOfLinks)
}

/// Owns memory returned by a Win32 security API that uses LocalAlloc.
struct LocalMemory<T>(*mut T);
impl<T> Drop for LocalMemory<T> {
    fn drop(&mut self) {
        // SAFETY: the non-null allocation belongs to this wrapper.
        unsafe { LocalFree(self.0.cast()) };
    }
}

fn user_sid() -> io::Result<LocalMemory<u16>> {
    let mut token = null_mut();
    // SAFETY: the process pseudo-handle is valid; token is a writable handle output.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken transferred ownership of this handle.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    let mut len = 0;
    // SAFETY: a null zero-sized buffer queries the required size.
    unsafe { GetTokenInformation(token.as_raw_handle(), TokenUser, null_mut(), 0, &mut len) };
    let mut buffer = vec![0usize; (len as usize).div_ceil(size_of::<usize>())];
    // SAFETY: the buffer is sufficiently aligned and has at least len writable bytes.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            len,
            &mut len,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    let mut sid = null_mut();
    // SAFETY: the TOKEN_USER and its SID are live in the aligned buffer.
    if unsafe { ConvertSidToStringSidW((*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid, &mut sid) }
        == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(LocalMemory(sid))
}

fn private_descriptor() -> io::Result<LocalMemory<std::ffi::c_void>> {
    let sid = user_sid()?;
    // SAFETY: the conversion returned a NUL-terminated wide SID.
    let len = (0..).take_while(|&i| unsafe { *sid.0.add(i) } != 0).count();
    let sid_text = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(sid.0, len) });
    let sddl: Vec<_> = format!("O:{sid_text}D:P(A;OICI;FA;;;{sid_text})")
        .encode_utf16()
        .chain([0])
        .collect();
    let mut descriptor = null_mut();
    // SAFETY: the SDDL is NUL-terminated and the output pointer is writable.
    if unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl.as_ptr(),
            1,
            &mut descriptor,
            null_mut(),
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(LocalMemory(descriptor))
}

pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    let descriptor = private_descriptor()?;
    let absolute = std::path::absolute(path)?;
    let (path, _) = code_config::windows_path::resolve(&absolute)?;
    let _parent = code_config::windows_path::pin_directories(
        path.parent()
            .ok_or_else(|| io::Error::other("missing directory parent"))?,
    )?;
    let wide: Vec<_> = path.as_os_str().encode_wide().chain([0]).collect();
    if wide[..wide.len() - 1].contains(&0) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "NUL in directory path",
        ));
    }
    let attributes = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor.0,
        bInheritHandle: 0,
    };
    // SAFETY: the path and the descriptor are valid for the duration of the call.
    if unsafe { CreateDirectoryW(wide.as_ptr(), &attributes) } == 0 {
        return Err(io::Error::last_os_error());
    }
    private_dir(&path).map(drop)
}

pub(crate) struct PrivateDirectory {
    _ancestors: Vec<File>,
    _security: File,
}

/// Validate the directory's access policy, keeping a handle that prevents
/// replacement of the final directory while the caller uses it.
pub(crate) fn private_dir(path: &Path) -> io::Result<PrivateDirectory> {
    let absolute = std::path::absolute(path)?;
    let ancestors = code_config::windows_path::pin_directories(&absolute)?;
    // SAFETY: the final directory handle is live and remains pinned, so
    // this requests ACL access to that exact object without a pathname lookup.
    let raw = unsafe {
        ReOpenFile(
            ancestors.last().unwrap().as_raw_handle(),
            READ_CONTROL,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_FLAG_BACKUP_SEMANTICS,
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a successful ReOpenFile transfers ownership.
    let file = unsafe { File::from_raw_handle(raw) };
    let mut actual_acl = null_mut();
    let mut owner: PSID = null_mut();
    let mut actual: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: the file handle is live and all requested output pointers are writable.
    let error = unsafe {
        GetSecurityInfo(
            file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            &mut actual_acl,
            null_mut(),
            &mut actual,
        )
    };
    if error != 0 {
        return Err(io::Error::from_raw_os_error(error as i32));
    }
    let actual = LocalMemory(actual);
    let expected = private_descriptor()?;
    let mut flags = 0;
    let mut revision = 0;
    let mut expected_acl = null_mut();
    let mut present = 0;
    let mut defaulted = 0;
    let mut expected_owner = null_mut();
    // SAFETY: both descriptors and their returned interior pointers remain
    // live throughout the comparison. Neither ACL is dereferenced if null.
    let matches = unsafe {
        GetSecurityDescriptorControl(actual.0, &mut flags, &mut revision) != 0
            && flags & SE_DACL_PROTECTED != 0
            && windows_sys::Win32::Security::GetSecurityDescriptorOwner(
                expected.0,
                &mut expected_owner,
                &mut defaulted,
            ) != 0
            && !owner.is_null()
            && !expected_owner.is_null()
            && EqualSid(owner, expected_owner) != 0
            && GetSecurityDescriptorDacl(
                expected.0,
                &mut present,
                &mut expected_acl,
                &mut defaulted,
            ) != 0
            && same_access(actual_acl, expected_acl)
    };
    if !matches {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is not restricted to this user", path.display()),
        ));
    }
    Ok(PrivateDirectory {
        _ancestors: ancestors,
        _security: file,
    })
}

/// Both ACLs came from the Windows security APIs and are live.
unsafe fn same_access(a: *const ACL, b: *const ACL) -> bool {
    use windows_sys::Win32::Security::ACE_HEADER;
    if a.is_null() || b.is_null() || unsafe { (*a).AceCount != 1 || (*b).AceCount != 1 } {
        return false;
    }
    let mut a_ace = null_mut();
    let mut b_ace = null_mut();
    unsafe {
        if GetAce(a, 0, &mut a_ace) == 0 || GetAce(b, 0, &mut b_ace) == 0 {
            return false;
        }
        let len = (*a_ace.cast::<ACE_HEADER>()).AceSize as usize;
        len == (*b_ace.cast::<ACE_HEADER>()).AceSize as usize
            && std::slice::from_raw_parts(a_ace.cast::<u8>(), len)
                == std::slice::from_raw_parts(b_ace.cast::<u8>(), len)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_directory_round_trip() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("private");
        create_private_dir(&path).unwrap();
        assert!(private_dir(&path).is_ok());
        assert_eq!(
            create_private_dir(&path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert!(private_dir(root.path()).is_err());
    }
}
