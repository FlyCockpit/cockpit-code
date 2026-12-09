//! One resolver for execution and policy, including HOME and symlinked ancestors.
use anyhow::{Context, Result, bail};
#[cfg(unix)]
use std::path::Component;
use std::path::{Path, PathBuf};
#[derive(Clone)]
pub struct Resolver {
    pub cwd: PathBuf,
    /// The scratch directories of all sessions.
    scratch: Option<PathBuf>,
    home: Option<PathBuf>,
}
impl Resolver {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            scratch: None,
            home: code_config::user_home(),
        }
    }
    pub(crate) fn with_scratch(mut self, scratch: Option<&Path>) -> Self {
        self.scratch = scratch.map(Path::to_owned);
        self
    }
    pub fn resolve(&self, raw: &str) -> Result<PathBuf> {
        walk(&self.named(raw)?)
    }
    /// The absolute path `raw` names, before any symlink is followed.
    pub(crate) fn named(&self, raw: &str) -> Result<PathBuf> {
        #[cfg(windows)]
        let windows_raw = normalize(raw)?;
        #[cfg(windows)]
        code_config::windows_path::validate(Path::new(&windows_raw))?;
        #[cfg(windows)]
        let raw = windows_raw.as_str();
        let literal = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            self.cwd.join(raw)
        };
        let cleaned;
        #[cfg(unix)]
        let literal_exists = literal.exists();
        #[cfg(windows)]
        let literal_exists = code_config::windows_path::resolve(&literal)?.1;
        let raw = if literal_exists {
            raw
        } else {
            cleaned = normalize(raw)?;
            &cleaned
        };
        #[cfg(windows)]
        code_config::windows_path::validate(Path::new(raw))?;
        let expanded = if raw == "~" {
            self.home.clone().context("HOME is not set")?
        } else if let Some(tail) = raw.strip_prefix("~/") {
            self.home.as_ref().context("HOME is not set")?.join(tail)
        } else if raw.starts_with('~') {
            bail!("~user paths are unsupported; use an absolute path")
        } else {
            PathBuf::from(raw)
        };
        #[cfg(windows)]
        let absolute = self.cwd.join(expanded);
        #[cfg(unix)]
        let absolute = if expanded.is_absolute() {
            // Salvage only a unique existing suffix inside cwd. Never redirect
            // a real absolute target or guess a destination for a new file.
            if !expanded.exists()
                && !self.literal(&expanded)
                && !expanded
                    .components()
                    .any(|c| matches!(c, Component::ParentDir))
            {
                let parts = expanded
                    .components()
                    .filter_map(|c| match c {
                        Component::Normal(p) => Some(p),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                let mut candidates = std::collections::BTreeSet::new();
                for start in 1..parts.len() {
                    let suffix: PathBuf = parts[start..].iter().collect();
                    let candidate = self.cwd.join(suffix);
                    if let Ok(real) = std::fs::canonicalize(&candidate)
                        && real.starts_with(&self.cwd)
                    {
                        candidates.insert(real);
                    }
                }
                if candidates.len() == 1 {
                    candidates.into_iter().next().unwrap()
                } else {
                    expanded
                }
            } else {
                expanded
            }
        } else {
            self.cwd.join(expanded)
        };
        #[cfg(windows)]
        return Ok(code_config::windows_path::resolve(&absolute)?.0);
        #[cfg(unix)]
        Ok(absolute)
    }
    /// Whether an absolute path is never a misspelling of one inside cwd: it
    /// lies, as spelled or with its symlinks resolved, among the scratch or
    /// temporary directories.
    #[cfg(unix)]
    fn literal(&self, path: &Path) -> bool {
        let real = walk(path);
        let temp = temp_dirs().into_iter().flat_map(|dir| {
            let real = std::fs::canonicalize(&dir).ok();
            std::iter::once(dir).chain(real)
        });
        self.scratch.iter().cloned().chain(temp).any(|dir| {
            path.starts_with(&dir) || real.as_ref().is_ok_and(|real| real.starts_with(&dir))
        })
    }
    /// The path the shell opens for an argv word it already expanded: joined
    /// to cwd, `..` applied after resolving symlinked prefixes. Unlike
    /// [`Self::resolve`] it strips no quotes, expands no `~` and salvages no
    /// suffix, so permission checks see the file the program would open.
    pub fn resolve_literal(&self, word: &str) -> Result<PathBuf> {
        #[cfg(windows)]
        code_config::windows_path::validate(Path::new(word))?;
        walk(&self.cwd.join(word))
    }
    pub fn validate(&self, path: &Path) -> Result<()> {
        if self.resolve(path.to_str().context("path is not UTF-8")?)? != path {
            bail!("prepared path changed; retry the operation");
        }
        Ok(())
    }
}

pub(crate) fn existing(path: &Path) -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    return std::fs::canonicalize(path);
    #[cfg(windows)]
    {
        code_config::windows_path::validate(path)?;
        let (path, present) = code_config::windows_path::resolve(&std::path::absolute(path)?)?;
        if present {
            Ok(path)
        } else {
            Err(std::io::ErrorKind::NotFound.into())
        }
    }
}

pub(crate) fn metadata(path: &Path) -> std::io::Result<std::fs::Metadata> {
    #[cfg(unix)]
    return std::fs::metadata(path);
    #[cfg(windows)]
    code_config::windows_path::metadata(path)
}

/// Where the open `file` really is, symlinks resolved: what was opened,
/// whatever its name now leads to. None where the system cannot say.
pub(crate) fn opened_path(file: &std::fs::File) -> Option<PathBuf> {
    #[cfg(unix)]
    let fd = std::os::fd::AsRawFd::as_raw_fd(file);
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/self/fd/{fd}")).ok()
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let mut buf = [0u8; libc::MAXPATHLEN as usize];
        // SAFETY: F_GETPATH writes a NUL-terminated path of at most MAXPATHLEN bytes.
        if unsafe { libc::fcntl(fd, libc::F_GETPATH, buf.as_mut_ptr()) } != 0 {
            return None;
        }
        let len = buf.iter().position(|&b| b == 0)?;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len])))
    }
    #[cfg(windows)]
    {
        code_config::windows_path::opened_path(file)
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
    {
        let _ = fd;
        None
    }
}

/// `/tmp` and the temporary directory Cockpit Code was started with. Shell
/// commands get another `TMPDIR`; this process keeps its own.
pub(crate) fn temp_dirs() -> Vec<PathBuf> {
    vec![PathBuf::from("/tmp"), std::env::temp_dir()]
}

/// Lexical walk that resolves each existing symlinked prefix before `..`.
#[cfg(unix)]
fn walk(absolute: &Path) -> Result<PathBuf> {
    let mut resolved = PathBuf::new();
    for part in absolute.components() {
        match part {
            Component::ParentDir => {
                resolved.pop();
            }
            Component::CurDir => {}
            _ => {
                resolved.push(part.as_os_str());
                if std::fs::symlink_metadata(&resolved).is_ok() {
                    resolved = std::fs::canonicalize(&resolved)
                        .with_context(|| format!("resolve {}", resolved.display()))?;
                }
            }
        }
    }
    Ok(resolved)
}

#[cfg(windows)]
fn walk(absolute: &Path) -> Result<PathBuf> {
    Ok(code_config::windows_path::resolve(absolute)?.0)
}

fn normalize(raw: &str) -> Result<String> {
    let mut text = raw;
    loop {
        let trimmed = text.trim();
        let inner = [('<', '>'), ('`', '`'), ('\"', '\"'), ('\'', '\'')]
            .into_iter()
            .find_map(|(open, close)| {
                trimmed
                    .strip_prefix(open)
                    .and_then(|s| s.strip_suffix(close))
            });
        if let Some(inner) = inner {
            text = inner;
        } else {
            break;
        }
    }
    if text.starts_with("file://") {
        return url::Url::parse(text)?
            .to_file_path()
            .map_err(|_| anyhow::anyhow!("file URL must name a local filesystem path"))?
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow::anyhow!("path is not UTF-8"));
    }
    Ok(text.to_owned())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn native_tool_paths_reject_remote_names_before_resolution() {
        let resolver = Resolver::new(std::env::temp_dir());
        for word in [
            r"\\server\share\file",
            r"\\?\UNC\server\share\file",
            "file://server/share/file",
        ] {
            assert!(resolver.resolve(word).is_err());
        }
    }
}
