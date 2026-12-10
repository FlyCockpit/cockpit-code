//! The one loader for every AGENTS.md put in front of a model: the agents'
//! prompt (global and project, for every agent and fork), the notice when one
//! changes, and the safety reviewer's. An AGENTS.md is shown only if [`read`]
//! returns [`Loaded::Shown`] for it.
//!
//! Wherever its links lead, the file opened must be a regular `.md` file
//! (ASCII case-insensitive) with one hard link, at most the caller's cap,
//! inside its [`Scope`] (the repository for a project file, the home directory
//! for the user's global one), and no name on its way a credential store or a
//! kernel view. A refusal is never shown to a model; [`log_refusal`] records it
//! for the user.
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Where an AGENTS.md may lead.
/// Frozen with each AGENTS.md source of a session, so it is read again under
/// the scope it was first read under, wherever the home is or `.git`s are now.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "kind")]
pub(crate) enum Scope {
    /// A repository's: inside the working directory or the repository root.
    Project {
        cwd: PathBuf,
        root: PathBuf,
        /// Where they were when the scope was made; see [`Scope::roots`].
        #[serde(default)]
        resolved: Vec<PathBuf>,
        /// Whether they held the home directory (and its browser profiles)
        /// when the scope was made; a scope saved without it is strict.
        #[serde(default = "strict", rename = "holdsHome")]
        holds_home: bool,
    },
    /// The user's own global one: inside the home directory.
    Global {
        home: PathBuf,
        #[serde(default)]
        resolved: Vec<PathBuf>,
    },
}

/// Why an AGENTS.md is not shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    NotMarkdown,
    Outside,
    Credential,
    KernelView,
    HardLink,
    NotAFile,
    TooLarge,
    NotUtf8,
    Unreadable,
}
impl Refusal {
    fn describe(self) -> &'static str {
        match self {
            Self::NotMarkdown => "it leads to a file whose name does not end in .md",
            Self::Outside => {
                "it leads outside the repository (or, for the global file, the home directory)"
            }
            Self::Credential => "a name on its way is a credential store",
            Self::KernelView => "it leads through a kernel view (/proc, /dev, /sys)",
            Self::HardLink => "the file has more than one hard link",
            Self::NotAFile => "it is not a regular file",
            Self::TooLarge => "it is over the size limit",
            Self::NotUtf8 => "it is not UTF-8",
            Self::Unreadable => "it could not be read",
        }
    }
}

/// What [`read`] found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Loaded {
    Absent,
    /// Where it really is, and its text.
    Shown {
        path: PathBuf,
        text: String,
    },
    Refused(Refusal),
}

/// Where the user's global AGENTS.md may be, first present first:
/// `~/AGENTS.md`, then `~/.agents/AGENTS.md`. Joined by component, so a
/// verbatim Windows home (`\\?\C:\...`) never gets a `/` it would take
/// literally. The first one present, shown or refused, is the global file:
/// a refused `~/AGENTS.md` hides the fallback.
pub(crate) fn global_candidates(home: &Path) -> [PathBuf; 2] {
    [
        home.join("AGENTS.md"),
        home.join(".agents").join("AGENTS.md"),
    ]
}

/// The repository `cwd` lies in: the nearest directory with a `.git`, else
/// `cwd`. A repository holding the home directory (dotfiles in `~/.git`) is
/// not the project of a directory below it: that is `cwd` alone.
pub(crate) fn project_root(cwd: &Path) -> &Path {
    let root = cwd
        .ancestors()
        .find(|p| crate::paths::metadata(&p.join(".git")).is_ok())
        .unwrap_or(cwd);
    // Both as spelled and as resolved, so no alias of either hides it.
    let forms = |dir: &Path| [Some(dir.to_owned()), crate::paths::existing(dir).ok()];
    let roots = forms(root);
    let holds_home = code_config::user_home().is_some_and(|home| {
        forms(&home)
            .iter()
            .flatten()
            .any(|home| roots.iter().flatten().any(|root| home.starts_with(root)))
    });
    if root != cwd && holds_home { cwd } else { root }
}

impl Scope {
    /// A project file's scope: its cwd and the repository it lies in.
    pub(crate) fn project(cwd: &Path) -> Self {
        Self::project_at(cwd, project_root(cwd))
    }
    /// A project file's scope in `cwd` of the repository at `root`.
    pub(crate) fn project_at(cwd: &Path, root: &Path) -> Self {
        let resolved = resolve(&[cwd, root]);
        let roots: Vec<PathBuf> = [cwd.to_owned(), root.to_owned()]
            .into_iter()
            .chain(resolved.iter().cloned())
            .collect();
        Self::Project {
            cwd: cwd.to_owned(),
            root: root.to_owned(),
            holds_home: crate::sensitive_paths::holds_home(&roots),
            resolved,
        }
    }
    /// A project scope of `name` alone, as it is spelled, with the strict
    /// denylist: for a directory whose guidance gets no new authority.
    pub(crate) fn only(name: &Path) -> Self {
        Self::Project {
            cwd: name.to_owned(),
            root: name.to_owned(),
            resolved: vec![],
            holds_home: true,
        }
    }
    /// The user's global file's scope: their home.
    pub(crate) fn global(home: &Path) -> Self {
        Self::Global {
            home: home.to_owned(),
            resolved: resolve(&[home]),
        }
    }
    /// The directory everything in the scope lies below: the repository
    /// root, or the home.
    pub(crate) fn root(&self) -> &Path {
        match self {
            Self::Project { root, .. } => root,
            Self::Global { home, .. } => home,
        }
    }
    /// The directories a file must be in: each as given, and where it was
    /// when the scope was made, never where its name leads now. A cwd since
    /// replaced by a link elsewhere (a checkout) grants nothing there.
    fn roots(&self) -> Vec<PathBuf> {
        let (given, resolved) = match self {
            Self::Project {
                cwd,
                root,
                resolved,
                ..
            } => (vec![cwd.clone(), root.clone()], resolved),
            Self::Global { home, resolved } => (vec![home.clone()], resolved),
        };
        given.into_iter().chain(resolved.iter().cloned()).collect()
    }
    fn is_credential(&self, roots: &[PathBuf], name: &Path) -> bool {
        match self {
            // In a repository its own names below it (`chromium/`) are not the
            // user's stores, unless it held the home when the scope was made.
            Self::Project { holds_home, .. } => {
                crate::sensitive_paths::credential_below_as(roots, name, *holds_home)
            }
            Self::Global { .. } => crate::sensitive_paths::credential_path(name),
        }
    }
    /// Why `name` cannot be where an AGENTS.md leads, if it cannot.
    fn refuse(&self, roots: &[PathBuf], name: &Path) -> Option<Refusal> {
        if kernel(name) {
            Some(Refusal::KernelView)
        } else if self.is_credential(roots, name) {
            Some(Refusal::Credential)
        } else if !roots.iter().any(|root| name.starts_with(root)) {
            Some(Refusal::Outside)
        } else if !markdown(name) {
            Some(Refusal::NotMarkdown)
        } else {
            None
        }
    }
}

fn strict() -> bool {
    true
}

/// Where `dirs` are now, those that are.
fn resolve(dirs: &[&Path]) -> Vec<PathBuf> {
    dirs.iter()
        .filter_map(|dir| crate::paths::existing(dir).ok())
        .collect()
}

/// The file name ends in `.md`, in any case, after a name.
fn markdown(path: &Path) -> bool {
    path.file_name().is_some_and(|name| {
        let name = name.to_string_lossy().to_ascii_lowercase();
        name.len() > 3 && name.ends_with(".md")
    })
}

#[cfg(unix)]
fn kernel(path: &Path) -> bool {
    crate::sensitive_paths::kernel(path)
}
#[cfg(windows)]
fn kernel(_: &Path) -> bool {
    false
}

/// The AGENTS.md at `path`, if it may be shown: see the module docs. What is
/// read is what was checked: opened at the resolved path, not through a link,
/// and checked again on the open file.
pub(crate) fn read(path: &Path, scope: &Scope, cap: usize) -> Loaded {
    match checked(path, scope, cap) {
        Ok(Some((path, text))) => Loaded::Shown { path, text },
        Ok(None) => Loaded::Absent,
        Err(refusal) => Loaded::Refused(refusal),
    }
}

/// Where a file leads is checked before what it is, so no link elsewhere
/// (`-> /dev/zero`, `-> ~/big.bin`) is told apart by its type or size.
fn checked(path: &Path, scope: &Scope, cap: usize) -> Result<Option<(PathBuf, String)>, Refusal> {
    let resolved = match crate::paths::existing(path) {
        Ok(resolved) => resolved,
        // Not there, or a link to nothing.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        // Windows refuses every reparse point on the way here.
        Err(_) => return Err(Refusal::Unreadable),
    };
    let roots = scope.roots();
    // Every name on the way, as spelled: a link at any hop (`AGENTS.md ->
    // ~/.ssh/x.md`, `.agents -> /proc/self/cwd`) is checked, wherever it ends.
    for name in crate::sensitive_paths::links(path) {
        if kernel(&name) {
            return Err(Refusal::KernelView);
        }
        if scope.is_credential(&roots, &name) {
            return Err(Refusal::Credential);
        }
    }
    if let Some(refusal) = scope.refuse(&roots, &resolved) {
        return Err(refusal);
    }
    // Opened without waiting for a FIFO's writer, and not through a link.
    let file = crate::file_text::open_nofollow(&resolved).map_err(|_| Refusal::Unreadable)?;
    let opened = file.metadata().map_err(|_| Refusal::Unreadable)?;
    // What was opened, wherever the names lead now, is held to the same rules.
    let real = crate::paths::opened_path(&file).ok_or(Refusal::Unreadable)?;
    if let Some(refusal) = scope.refuse(&roots, &real) {
        return Err(refusal);
    }
    #[cfg(unix)]
    let links = opened.nlink();
    #[cfg(windows)]
    let links = u64::from(crate::windows_fs::hard_links(&file).map_err(|_| Refusal::Unreadable)?);
    if !opened.is_file() {
        return Err(Refusal::NotAFile);
    }
    // A hard link has no name to check.
    if links != 1 {
        return Err(Refusal::HardLink);
    }
    if opened.len() > cap as u64 {
        return Err(Refusal::TooLarge);
    }
    let text = crate::file_text::read_opened(file, cap).map_err(|e| match e.kind() {
        std::io::ErrorKind::InvalidData => Refusal::NotUtf8,
        std::io::ErrorKind::FileTooLarge => Refusal::TooLarge,
        _ => Refusal::Unreadable,
    })?;
    Ok(Some((resolved, text)))
}

/// The session's record of the AGENTS.md files it did not show.
const LOG: &str = "guidance-refusals.log";
/// Lines the record keeps at most.
const LOG_LINES: usize = 256;

/// Records once, in `session_dir`, that the AGENTS.md at `path` was not shown
/// and why, so the user can find out why their guidance is missing. Nothing
/// of it reaches a model.
pub(crate) fn log_refusal(session_dir: &Path, path: &Path, refusal: Refusal) {
    use std::io::{Read, Seek, Write};
    // One writer at a time, so a line is checked and written as one.
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    // Quoted, so no name makes a line of its own.
    let entry = format!("{path:?}\t{}", refusal.describe());
    // One open of the record itself (never through a link, never waiting on
    // a FIFO), a regular file, checked and appended through the same handle.
    let mut options = std::fs::OpenOptions::new();
    options.read(true).append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(
        &mut options,
        libc::O_NOFOLLOW | libc::O_NONBLOCK,
    );
    // On Windows the reparse point itself, never what it leads to.
    #[cfg(windows)]
    crate::windows_fs::lock_options(&mut options);
    let log = session_dir.join(LOG);
    let Ok(mut file) = options.open(&log) else {
        return;
    };
    // A regular file with one name, no reparse point.
    #[cfg(unix)]
    let single = file
        .metadata()
        .is_ok_and(|meta| std::os::unix::fs::MetadataExt::nlink(&meta) == 1);
    #[cfg(windows)]
    let single = crate::windows_fs::check_lock(&file).is_ok();
    if !single {
        return;
    }
    // The file opened is the record itself, not one a link there leads to
    // (on Windows, where the open above follows links, too).
    let intended = crate::paths::existing(session_dir)
        .ok()
        .map(|dir| dir.join(LOG));
    if crate::paths::opened_path(&file).is_none_or(|real| Some(real) != intended) {
        return;
    }
    let cap = (LOG_LINES * 4096) as u64;
    if !file
        .metadata()
        .is_ok_and(|meta| meta.is_file() && meta.len() <= cap)
        || file.rewind().is_err()
    {
        return;
    }
    let mut known = String::new();
    if (&mut file).take(cap).read_to_string(&mut known).is_err()
        || known.lines().count() >= LOG_LINES
        || known
            .lines()
            .any(|line| line.split_once('\t').is_some_and(|(_, rest)| rest == entry))
    {
        return;
    }
    let line = format!("{}\t{entry}\n", chrono::Utc::now().to_rfc3339());
    let _ = file.write_all(line.as_bytes());
}

#[cfg(test)]
mod tests;
