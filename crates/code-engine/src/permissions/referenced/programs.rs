//! Which program runs a named script: a shell of the system, found as the
//! command's shell finds it, never one the agent could have put in its way.
use crate::sensitive_paths::{kernel, links};
use std::path::{Path, PathBuf};

/// The shells whose scripts are named: they run what the script holds and
/// nothing beside it.
pub(super) const SHELLS: &[&str] = &["sh", "bash", "dash"];

/// The script operand of a shell's `args`, if it runs one: no command string,
/// stdin, option or login that runs other code first, and only options known
/// to change nothing about what runs.
pub(super) fn shell_script(args: &[String]) -> Option<&String> {
    const FLAGS: &[&str] = &[
        "--norc",
        "--noprofile",
        "--posix",
        "--verbose",
        "--restricted",
        "--noediting",
    ];
    // Only these: `-k` makes words anywhere set the environment, `-P` changes
    // what `..` is, `-f` and `+B` what a word expands to.
    const LETTERS: &str = "enuvx";
    let mut words = args.iter();
    while let Some(arg) = words.next() {
        if arg == "--" {
            return words.next();
        }
        if arg.starts_with("--") {
            if !FLAGS.contains(&arg.as_str()) {
                return None;
            }
            continue;
        }
        let Some(cluster) = arg.strip_prefix(['-', '+']) else {
            return Some(arg);
        };
        if cluster.is_empty() || !cluster.chars().all(|letter| LETTERS.contains(letter)) {
            return None;
        }
    }
    None
}

/// Where the program `name` runs from, symlinks resolved: a path as given,
/// else the first executable file of that name in `search` (`PATH`).
pub(super) fn locate(name: &str, cwd: &Path, search: Option<&str>) -> Option<PathBuf> {
    if name.contains('/') {
        return std::fs::canonicalize(cwd.join(name)).ok();
    }
    for dir in search?.split(':') {
        // An empty or relative entry is searched in the command's directory.
        if !Path::new(dir).is_absolute() {
            return None;
        }
        let path = Path::new(dir).join(name);
        // As the shell searches: a regular file this user may execute.
        if std::fs::metadata(&path).is_ok_and(|meta| meta.is_file())
            && accessible(&path, libc::X_OK)
        {
            return std::fs::canonicalize(path).ok();
        }
    }
    None
}

/// Where bash finds the script `name` it is given without a slash and does
/// not find in its directory: the first readable entry of that name in
/// `search` (`PATH`) that is no directory, whatever else it is, symlinks
/// resolved; `Some(None)` for none. None when an empty or relative entry
/// makes it depend on the command's directory. Nothing is opened. An entry
/// whose links reach a kernel view (`/dev/stdin` and the like) is returned
/// unresolved at once: probing it with `access`/`metadata`/`canonicalize`
/// would follow this process's own standard input instead of the command's,
/// and bash stops at it rather than looking further down `PATH`.
pub(super) fn locate_script(name: &str, search: Option<&str>) -> Option<Option<PathBuf>> {
    for dir in search.unwrap_or_default().split(':') {
        if !Path::new(dir).is_absolute() {
            return None;
        }
        let path = Path::new(dir).join(name);
        // `links` reads the links themselves and never follows this
        // process's standard input, unlike the probes below.
        if links(&path).iter().any(|hop| kernel(hop)) {
            return Some(Some(path));
        }
        if accessible(&path, libc::R_OK)
            && std::fs::metadata(&path).is_ok_and(|meta| !meta.is_dir())
        {
            return Some(Some(std::fs::canonicalize(&path).unwrap_or(path)));
        }
    }
    Some(None)
}

/// Whether this user may access `path` as `mode` asks (access(2): nothing
/// is opened).
fn accessible(path: &Path, mode: libc::c_int) -> bool {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::CString::new(path.as_os_str().as_bytes()).is_ok_and(|c| {
        // SAFETY: `c` is a NUL-terminated path.
        unsafe { libc::access(c.as_ptr(), mode) == 0 }
    })
}

/// Whether `program`, symlinks resolved, is a shell of [`SHELLS`] by its own
/// name, outside every directory in `untrusted` (where the agent may write).
pub(super) fn trusted_shell(program: &Path, untrusted: &[PathBuf]) -> bool {
    program
        .file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| SHELLS.contains(&name))
        && trusted(program, untrusted)
}

fn trusted(program: &Path, untrusted: &[PathBuf]) -> bool {
    use std::os::unix::fs::MetadataExt;
    // Nor in a directory anyone may write in (`/var/tmp`).
    let shared = program
        .parent()
        .is_none_or(|dir| std::fs::metadata(dir).is_ok_and(|m| m.mode() & 0o002 != 0));
    program.is_absolute()
        && !kernel(program)
        && !shared
        && !untrusted.iter().any(|dir| program.starts_with(dir))
}

/// The shell a program run by its path runs in, if it runs as what it holds:
/// `Some(None)` for a binary or a script without `#!` (the shell runs it
/// itself), `Some(Some(shell))` for a `#!` line naming a trusted shell, with
/// `env NAME` resolved by `search`, and options that leave it running that
/// script alone. None otherwise.
pub(super) fn interpreter(
    program: &Path,
    untrusted: &[PathBuf],
    search: Option<&str>,
) -> Option<Option<PathBuf>> {
    let line = first_line(program)?;
    let Some(rest) = line.strip_prefix(b"#!") else {
        return Some(None);
    };
    // As the kernel reads it: printable ASCII, the interpreter up to the first
    // space or tab, and the rest, trimmed, as one argument.
    if !rest
        .iter()
        .all(|b| *b == b'\t' || (b' '..=b'~').contains(b))
    {
        return None;
    }
    let line = std::str::from_utf8(rest).ok()?.trim_matches([' ', '\t']);
    let (named, argument) = line
        .split_once([' ', '\t'])
        .map_or((line, ""), |(named, rest)| {
            (named, rest.trim_matches([' ', '\t']))
        });
    let mut shell = std::fs::canonicalize(Path::new(named).is_absolute().then_some(named)?).ok()?;
    let mut words = Vec::new();
    if shell.file_name().and_then(|name| name.to_str()) == Some("env") {
        // `env NAME` only: env's own options run other things.
        let name_only = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
        if !trusted(&shell, untrusted)
            || argument.is_empty()
            || argument.starts_with('-')
            || !argument.chars().all(name_only)
        {
            return None;
        }
        shell = locate(argument, Path::new("/"), search)?;
    } else if !argument.is_empty() {
        words.push(argument.to_owned());
    }
    if !trusted_shell(&shell, untrusted) {
        return None;
    }
    let operand = program.display().to_string();
    words.push(operand.clone());
    (shell_script(&words) == Some(&operand)).then_some(Some(shell))
}

/// The first line of the regular file `path`, opened neither through a link
/// nor blocking on a FIFO: at most 255 bytes, as the kernel reads it.
pub(super) fn first_line(path: &Path) -> Option<Vec<u8>> {
    use std::os::unix::fs::OpenOptionsExt;
    if kernel(path) {
        return None;
    }
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut head = Vec::new();
    // The kernel reads at most 255 bytes of a `#!` line: a longer one says
    // something else to it than to whoever reads it whole.
    std::io::Read::read_to_end(&mut std::io::Read::take(file, 256), &mut head).ok()?;
    match head.iter().position(|b| *b == b'\n') {
        Some(end) if end < 255 => head.truncate(end),
        Some(_) => return None,
        None if head.len() > 255 => return None,
        None => {}
    }
    Some(head)
}
