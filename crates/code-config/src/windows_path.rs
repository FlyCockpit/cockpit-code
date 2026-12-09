use std::ffi::OsStr;

/// A filesystem name suitable for passing to Windows path APIs. Exclude
/// alternate data streams, DOS devices, and Win32's collapsed path aliases.
pub fn is_normal_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    if name.is_empty()
        || name.ends_with([' ', '.'])
        || name.contains([':', '\\', '/', '<', '>', '"', '|', '?', '*'])
        || name.chars().any(|c| c < ' ')
    {
        return false;
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let stem = stem.to_ascii_uppercase();
    !matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
        .is_some_and(|n| {
            matches!(
                n,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
}

/// Compare Windows names using the system's ordinal case rules.
pub fn eq_ignore_case(left: &OsStr, right: &OsStr) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

    if left == right {
        return true;
    }
    let left: Vec<_> = left.encode_wide().collect();
    let right: Vec<_> = right.encode_wide().collect();
    let (Ok(left_len), Ok(right_len)) = (i32::try_from(left.len()), i32::try_from(right.len()))
    else {
        return false;
    };
    // SAFETY: both UTF-16 buffers are live for their specified lengths.
    (unsafe { CompareStringOrdinal(left.as_ptr(), left_len, right.as_ptr(), right_len, 1) })
        == CSTR_EQUAL
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_windows_devices_streams_and_normalized_aliases() {
        for name in [
            "NuL.txt",
            "COM²",
            "LPT1 .txt",
            "a:stream",
            "a.",
            "a ",
            "a\\b",
            "a/b",
        ] {
            assert!(!is_normal_name(OsStr::new(name)), "{name}");
        }
        for name in ["COM10.txt", "valid file.txt", "文.txt"] {
            assert!(is_normal_name(OsStr::new(name)), "{name}");
        }
    }
}

mod directory;
mod local;
pub use directory::directory_names;
pub use local::{
    ensure_directories, metadata, open_beneath, open_file, opened_path, pin_directories, resolve,
    validate,
};
