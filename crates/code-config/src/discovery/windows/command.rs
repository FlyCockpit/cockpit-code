use std::{
    cmp::Ordering,
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    io,
    os::windows::ffi::{OsStrExt, OsStringExt},
    path::{Path, PathBuf},
};
use windows_sys::Win32::{
    Globalization::{CSTR_EQUAL, CompareStringOrdinal},
    System::SystemInformation::{GetSystemDirectoryW, GetWindowsDirectoryW},
};

pub(super) struct Prepared {
    pub(super) application: Vec<u16>,
    pub(super) args: Vec<u16>,
    pub(super) environment: Vec<u16>,
    pub(super) cwd: Vec<u16>,
}

pub(super) fn prepare(
    argv: &[String],
    overrides: &BTreeMap<String, String>,
    cwd: Option<&Path>,
) -> io::Result<Prepared> {
    let cwd = cwd.map_or_else(env::current_dir, std::path::absolute)?;
    let program = locate(&argv[0], Some(overrides), &cwd)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "discovery executable not found"))?;
    Ok(Prepared {
        application: wide_z(program.as_os_str())?,
        args: command_line(program.as_os_str(), &argv[1..])?,
        environment: environment_block(env::vars_os(), overrides)?,
        cwd: wide_z(cwd.as_os_str())?,
    })
}

pub(super) fn helper_application() -> io::Result<Vec<u16>> {
    let system = system_path(GetSystemDirectoryW)
        .ok_or_else(|| io::Error::other("could not resolve the Windows system directory"))?;
    // Use a system executable at an absolute path. Its thread is never resumed.
    wide_z(system.join("rundll32.exe").as_os_str())
}

pub(in crate::discovery_process) fn on_path(program: &str) -> bool {
    !program.contains(['/', '\\', ':'])
}

pub(in crate::discovery_process) fn locate(
    program: &str,
    overrides: Option<&BTreeMap<String, String>>,
    cwd: &Path,
) -> Option<PathBuf> {
    let mut name = PathBuf::from(program);
    name.file_name()?;
    if program.contains(['\0', '"', '\r', '\n']) || program.ends_with(['/', '\\']) {
        return None;
    }
    if name.extension().is_none() {
        name.set_extension("exe");
    }
    // A discovery command launches native argv directly. A batch file requires cmd.exe.
    let is_exe = |path: &Path| {
        path.extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    };
    if !is_exe(&name) {
        return None;
    }
    let find = |dir: &Path| {
        let candidate = cwd.join(dir).join(&name).canonicalize().ok()?;
        (is_exe(&candidate) && candidate.is_file()).then_some(candidate)
    };
    if !on_path(program) {
        return find(Path::new(""));
    }
    let search = |path: &OsStr| {
        env::split_paths(path)
            .filter(|dir| !dir.as_os_str().is_empty())
            .find_map(|dir| find(&dir))
    };
    let configured_path = overrides.and_then(|vars| {
        vars.iter()
            .rev()
            .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            .map(|(_, value)| OsStr::new(value))
    });
    configured_path
        .and_then(search)
        .or_else(|| find(env::current_exe().ok()?.parent()?))
        .or_else(|| find(&system_path(GetSystemDirectoryW)?))
        .or_else(|| find(&system_path(GetWindowsDirectoryW)?))
        .or_else(|| search(&env::var_os("PATH")?))
}

fn system_path(directory: unsafe extern "system" fn(*mut u16, u32) -> u32) -> Option<PathBuf> {
    let mut buffer = vec![0; 260];
    let mut len = unsafe { directory(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    if len >= buffer.len() {
        buffer.resize(len, 0);
        len = unsafe { directory(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    }
    (len > 0 && len < buffer.len()).then(|| OsString::from_wide(&buffer[..len]).into())
}

fn wide_z(value: &OsStr) -> io::Result<Vec<u16>> {
    let mut wide: Vec<_> = value.encode_wide().collect();
    if wide.contains(&0) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"));
    }
    wide.push(0);
    Ok(wide)
}

fn command_line(program: &OsStr, args: &[String]) -> io::Result<Vec<u16>> {
    // The first token uses the executable-name rules. Later tokens use CRT quoting.
    let executable = wide_z(program)?;
    let mut line = vec![b'"' as u16];
    line.extend_from_slice(&executable[..executable.len() - 1]);
    line.push(b'"' as u16);
    for arg in args {
        if arg.contains('\0') {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"));
        }
        let quoted = arg.is_empty() || arg.contains([' ', '\t']);
        line.push(b' ' as u16);
        if quoted {
            line.push(b'"' as u16);
        }
        let mut backslashes = 0;
        for ch in arg.encode_utf16() {
            match ch {
                ch if ch == b'\\' as u16 => backslashes += 1,
                ch => {
                    if ch == b'"' as u16 {
                        backslashes = backslashes * 2 + 1;
                    }
                    line.extend(std::iter::repeat_n(b'\\' as u16, backslashes));
                    backslashes = 0;
                    line.push(ch);
                }
            }
        }
        line.extend(std::iter::repeat_n(
            b'\\' as u16,
            if quoted { backslashes * 2 } else { backslashes },
        ));
        if quoted {
            line.push(b'"' as u16);
        }
    }
    line.push(0);
    Ok(line)
}

fn environment_block(
    inherited: impl Iterator<Item = (OsString, OsString)>,
    overrides: &BTreeMap<String, String>,
) -> io::Result<Vec<u16>> {
    let mut vars: Vec<_> = inherited
        .map(|(key, value)| (key.encode_wide().collect::<Vec<_>>(), value))
        .collect();
    for (key, value) in overrides {
        if key.is_empty() || key.contains(['\0', '=']) || key.len() > 32767 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid discovery environment variable name",
            ));
        }
        vars.push((key.encode_utf16().collect(), value.into()));
    }
    let compare = |left: &[u16], right: &[u16]| {
        // Windows compares UTF-16 names with its own invariant uppercase mapping.
        unsafe {
            CompareStringOrdinal(
                left.as_ptr(),
                left.len() as i32,
                right.as_ptr(),
                right.len() as i32,
                1,
            )
        }
        .cmp(&CSTR_EQUAL)
    };
    vars.sort_by(|(left, _), (right, _)| compare(left, right));
    vars.dedup_by(|next, retained| {
        if compare(&next.0, &retained.0) == Ordering::Equal {
            std::mem::swap(next, retained);
            return true;
        }
        false
    });
    // Each entry is NUL-terminated, followed by a final NUL. An empty block has two NULs.
    let mut block = Vec::new();
    if vars.is_empty() {
        block.push(0);
    }
    for (key, value) in vars {
        block.extend(key);
        block.push(b'=' as u16);
        block.extend(wide_z(&value)?);
    }
    block.push(0);
    Ok(block)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn argv_uses_windows_crt_quoting() {
        for (arg, expected) in [
            ("", r#""""#),
            ("one two", r#""one two""#),
            ("one\ttwo", "\"one\ttwo\""),
            (r#"one two\"#, r#""one two\\""#),
            (r#"one\"two"#, r#"one\\\"two"#),
            (r#"one\"#, r#"one\"#),
            ("漢字&%", "漢字&%"),
        ] {
            let line =
                command_line(OsStr::new(r"C:\program files\tool.exe"), &[arg.into()]).unwrap();
            assert_eq!(line.last(), Some(&0));
            let line = String::from_utf16(&line[..line.len() - 1]).unwrap();
            assert_eq!(line, format!(r#""C:\program files\tool.exe" {expected}"#));
        }
        assert!(command_line(OsStr::new("tool.exe"), &["bad\0argument".into()]).is_err());
    }

    #[test]
    fn environment_is_sorted_terminated_and_overridden_case_insensitively() {
        let inherited = [("Z", "z"), ("Path", "old"), ("b", "b")]
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()));
        let overrides = BTreeMap::from([("A".into(), "é".into()), ("PATH".into(), "new".into())]);
        let block = environment_block(inherited, &overrides).unwrap();
        assert_eq!(
            String::from_utf16(&block).unwrap(),
            "A=é\0b=b\0PATH=new\0Z=z\0\0"
        );
        assert_eq!(
            environment_block(std::iter::empty(), &BTreeMap::new()).unwrap(),
            [0, 0]
        );
        let invalid = BTreeMap::from([("A=B".into(), "bad".into())]);
        assert!(environment_block(std::iter::empty(), &invalid).is_err());
        let invalid = BTreeMap::from([("A".into(), "bad\0value".into())]);
        assert!(environment_block(std::iter::empty(), &invalid).is_err());
    }
}
