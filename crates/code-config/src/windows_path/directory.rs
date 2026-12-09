use super::{is_normal_name, local::open_directory};
use std::{
    ffi::OsString,
    io,
    mem::{offset_of, size_of},
    os::windows::{ffi::OsStringExt, io::AsRawHandle},
    path::Path,
};
use windows_sys::Win32::{
    Foundation::ERROR_NO_MORE_FILES,
    Storage::FileSystem::{
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_ID_BOTH_DIR_INFO, FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo,
        GetFileInformationByHandleEx,
    },
};

/// List names relative to an open local directory handle. Skip reparse points
/// and names that cannot be safely opened by a later lookup.
pub fn directory_names(path: &Path, skip_hidden: bool) -> io::Result<Vec<(OsString, bool)>> {
    let directory = open_directory(path)?;
    let mut storage = vec![0u64; 8192];
    let bytes = storage.len() * size_of::<u64>();
    let buffer = storage.as_mut_ptr().cast::<u8>();
    let mut class = FileIdBothDirectoryRestartInfo;
    let mut names = Vec::new();
    loop {
        // SAFETY: directory is live and buffer is aligned and writable for bytes.
        if unsafe {
            GetFileInformationByHandleEx(
                directory.as_raw_handle(),
                class,
                buffer.cast(),
                bytes as u32,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                Ok(names)
            } else {
                Err(error)
            };
        }
        class = FileIdBothDirectoryInfo;
        let mut offset = 0;
        loop {
            const NAME: usize = offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
            if offset > bytes - size_of::<FILE_ID_BOTH_DIR_INFO>() {
                return Err(io::ErrorKind::InvalidData.into());
            }
            // SAFETY: the fixed header is in bounds. The kernel aligns records,
            // but an unaligned read also handles an invalid offset safely.
            let entry = unsafe {
                buffer
                    .add(offset)
                    .cast::<FILE_ID_BOTH_DIR_INFO>()
                    .read_unaligned()
            };
            let name_bytes = entry.FileNameLength as usize;
            if name_bytes % 2 != 0 || name_bytes > bytes - offset - NAME || offset % 2 != 0 {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut skip = FILE_ATTRIBUTE_REPARSE_POINT;
            if skip_hidden {
                skip |= FILE_ATTRIBUTE_HIDDEN;
            }
            if entry.FileAttributes & skip == 0 {
                // SAFETY: the preceding bounds and alignment checks cover the name.
                let name = unsafe {
                    std::slice::from_raw_parts(buffer.add(offset + NAME).cast(), name_bytes / 2)
                };
                let name = OsString::from_wide(name);
                if is_normal_name(&name) {
                    names.push((name, entry.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0));
                }
            }
            let next = entry.NextEntryOffset as usize;
            if next == 0 {
                break;
            }
            if next < NAME + name_bytes || next >= bytes - offset {
                return Err(io::ErrorKind::InvalidData.into());
            }
            offset += next;
        }
    }
}
