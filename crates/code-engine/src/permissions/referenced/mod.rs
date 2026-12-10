//! Files a shell action names to run or feed in. The safety reviewer may read
//! exactly these even outside its read scope, and its approval holds only
//! while what it saw of them stays as it was.
#[cfg(all(test, unix))]
use super::credential_path;
#[cfg(unix)]
use super::{classify, credential_below};
mod gate;
#[cfg(unix)]
mod programs;
#[cfg(unix)]
mod scan;
use crate::read_only::Receipt;
#[cfg(unix)]
pub(crate) use programs::kernel;
#[cfg(unix)]
use scan::Scanned;
#[cfg(unix)]
pub(crate) use scan::plain_for_any_shell;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

/// The largest named file outside its scope the reviewer may read.
pub(crate) const MAX_BYTES: u64 = 128 * 1024;

/// A file's device and inode: what the reviewer opens must be this file.
#[cfg(unix)]
pub(crate) type FileId = (u64, u64);
#[cfg(windows)]
pub(crate) type FileId = (u64, u128);

/// The files an action names, symlinks resolved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Referenced {
    /// Regular files and their ids.
    pub files: BTreeMap<PathBuf, FileId>,
    /// What each named word resolved to, in order: the role of each file.
    pub resolutions: Vec<(String, Option<PathBuf>)>,
    /// Every name a named file had on the way from its word, links
    /// included, and the file it named.
    pub names: BTreeMap<PathBuf, PathBuf>,
    /// Named regular files with other names (hard links), which no path
    /// check can follow: the reviewer reads them by no name.
    pub unreadable: BTreeMap<PathBuf, FileId>,
    /// Whether the named script is read into the command's own shell.
    pub sourced: bool,
    /// Why no approval can rest on what the action names.
    pub unpinnable: Option<String>,
    /// The shells that run what it names, and the sha256 of each: one
    /// changed after the review is not the one it saw.
    pub shells: BTreeMap<PathBuf, String>,
    /// How many named files are credential stores, which stay unreadable.
    /// Not their names: an expanded name may carry a variable's secret value.
    pub blocked: usize,
}
impl Referenced {
    pub(crate) fn paths(&self) -> BTreeSet<PathBuf> {
        self.files.keys().cloned().collect()
    }
    /// The identity of each named file, readable or not.
    fn ids(&self) -> BTreeMap<PathBuf, FileId> {
        let all = self.files.iter().chain(&self.unreadable);
        all.map(|(path, id)| (path.clone(), *id)).collect()
    }
}

/// The files `command`, run by `shell` in `cwd` with the environment `env`,
/// names to run or feed in. A shell that runs them must be found outside
/// `untrusted`, the directories the agent may write in.
#[cfg(unix)]
pub(crate) fn files(
    shell: &str,
    command: &str,
    cwd: &Path,
    env: classify::Env<'_>,
    untrusted: &[PathBuf],
) -> Referenced {
    use std::os::unix::fs::MetadataExt;
    let resolver = crate::paths::Resolver::new(cwd.to_owned());
    let real = |word: &str| std::fs::canonicalize(cwd.join(word)).ok();
    // The project: the directory it runs in and its git root, as spelled and
    // resolved. Not the temporary directories.
    let project: Vec<PathBuf> = std::iter::once(cwd)
        .chain(cwd.ancestors().find(|dir| dir.join(".git").exists()))
        .flat_map(|dir| [Some(dir.to_owned()), std::fs::canonicalize(dir).ok()])
        .flatten()
        .collect();
    let Some(Scanned {
        words: mut named,
        outputs,
        shell: interpreter,
        script,
        executable,
        sourced,
    }) = scan::scan(shell, command, env)
    else {
        return Referenced::default();
    };
    let search = env("PATH");
    // bash looks a script name without a slash up in PATH when it is not in
    // the directory it runs in. That file is not one the review reads: only
    // where it is holds the approval, and a FIFO or device there names
    // nothing at all (bash would read from it instead).
    let mut unpinnable = None;
    let mut lookup = None;
    let mut aside = false;
    if let Some(word) = script.filter(|w| !w.contains('/') && !cwd.join(w).exists()) {
        match programs::locate_script(&word, search.as_deref()) {
            Some(found) => {
                aside = found
                    .as_deref()
                    .is_some_and(|path| kernel(path) || !path.is_file());
                named.retain(|w| *w != word);
                lookup = Some((format!("PATH:{word}"), found));
            }
            None => {
                unpinnable = Some(format!(
                    "where `{word}` is in PATH depends on the command's directory"
                ))
            }
        }
    }
    // What each word names now: when nothing may be read, this still holds
    // the approval to the same files, also one made while it was reviewed.
    let snapshot: Vec<(String, Option<PathBuf>)> = named
        .iter()
        .map(|word| (word.clone(), real(word)))
        .chain(lookup)
        .collect();
    let none = || Referenced {
        resolutions: snapshot.clone(),
        unpinnable: unpinnable.clone(),
        ..Referenced::default()
    };
    if unpinnable.is_some() || aside {
        return none();
    }
    let mut referenced = Referenced {
        sourced,
        resolutions: snapshot
            .iter()
            .filter(|(w, _)| w.starts_with("PATH:"))
            .cloned()
            .collect(),
        ..Referenced::default()
    };
    // The shell that runs a named script, as the command's shell finds it.
    if let Some(word) = interpreter {
        match programs::locate(&word, cwd, search.as_deref()) {
            Some(path) if programs::trusted_shell(&path, untrusted) => {
                let Some(hash) = crate::read_only::digest(&path) else {
                    return none();
                };
                referenced.shells.insert(path.clone(), hash);
                referenced.resolutions.push((word, Some(path)));
            }
            _ => return none(),
        }
    }
    if let Some(word) = executable {
        let Some(program) = real(&word) else {
            return none();
        };
        match programs::interpreter(&program, untrusted, search.as_deref()) {
            Some(shell) => {
                if let Some(path) = &shell {
                    let Some(hash) = crate::read_only::digest(path) else {
                        return none();
                    };
                    referenced.shells.insert(path.clone(), hash);
                }
                referenced.resolutions.push((format!("#!{word}"), shell));
            }
            None => return none(),
        }
    }
    // A file the command itself writes is not what the reviewer read.
    let mut written = BTreeSet::new();
    let mut written_ids = BTreeSet::new();
    for word in &outputs {
        let device = ["/dev/null", "/dev/stdout", "/dev/stderr", "/dev/tty"];
        if device.iter().any(|d| word == d) {
            continue;
        }
        let path = real(word).or_else(|| resolver.resolve_literal(word).ok());
        let Some(path) = path else {
            return none();
        };
        // `/proc/self/cwd/x` is this process's directory, not the command's.
        if links(&cwd.join(word))
            .iter()
            .chain([&path])
            .any(|p| kernel(p))
        {
            return none();
        }
        if let Ok(meta) = std::fs::metadata(&path) {
            // A FIFO or device may wait, with time to change a named file.
            if !meta.is_file() {
                return none();
            }
            written_ids.insert((meta.dev(), meta.ino()));
        }
        written.insert(path);
    }
    for word in named {
        let written_as = cwd.join(&word);
        let resolved = resolver.resolve_literal(&word).ok();
        let real = real(&word);
        referenced.resolutions.push((word, real.clone()));
        let names: Vec<PathBuf> = links(&written_as)
            .into_iter()
            .chain(resolved)
            .chain(real.clone())
            .collect();
        // A FIFO or device may wait, with time to change a named file.
        if real.as_ref().is_some_and(|real| {
            real != Path::new("/dev/null") && std::fs::metadata(real).is_ok_and(|m| !m.is_file())
        }) {
            return none();
        }
        // Every name on the way counts: `~/.netrc` may link elsewhere.
        // In the project by its names there, as for reads; elsewhere whole.
        if names.iter().any(|name| credential_below(&project, name)) {
            referenced.blocked += 1;
            continue;
        }
        // Kernel views of this process, not files the command gets; any but
        // `/dev/null` may also wait.
        if names.iter().any(|name| kernel(name)) {
            if real.as_deref() == Some(Path::new("/dev/null")) {
                continue;
            }
            return none();
        }
        let Some((real, meta)) = real.and_then(|real| Some((real.clone(), opened(&real)?))) else {
            continue;
        };
        let id = (meta.dev(), meta.ino());
        if written.contains(&real) || written_ids.contains(&id) {
            return none();
        }
        if !meta.is_file() {
            // A FIFO or device may wait, with time to change a named file.
            return none();
        }
        for name in names {
            referenced.names.insert(name, real.clone());
        }
        // Another name of the same file is not one a path check can see.
        if meta.nlink() == 1 {
            referenced.files.insert(real, id);
        } else {
            referenced.unreadable.insert(real, id);
        }
    }
    referenced
}

/// The metadata of the file at `path` as opened there: not through a link,
/// not waiting on a FIFO, and only if the opened file really is at `path`.
#[cfg(unix)]
fn opened(path: &Path) -> Option<std::fs::Metadata> {
    let file = crate::file_text::open_nofollow(path).ok()?;
    (crate::paths::opened_path(&file)? == path).then_some(file.metadata().ok()?)
}

/// `path` and each path the symlinks on its way lead to, as they spell it.
#[cfg(unix)]
pub(crate) fn links(path: &Path) -> Vec<PathBuf> {
    use std::path::Component;

    let mut found = vec![path.to_owned()];
    let mut current = path.to_owned();
    'hops: for _ in 0..40 {
        let mut prefix = PathBuf::new();
        let parts: Vec<Component> = current.components().collect();
        for (index, part) in parts.iter().enumerate() {
            prefix.push(part);
            let Ok(target) = std::fs::read_link(&prefix) else {
                continue;
            };
            let mut next = prefix.parent().unwrap_or(Path::new("/")).join(target);
            next.extend(&parts[index + 1..]);
            found.push(next.clone());
            current = next;
            continue 'hops;
        }
        break;
    }
    found
}

/// Guarded Windows opens refuse reparse traversal. Do not probe the unchecked
/// link targets when collecting additional names for the policy.
#[cfg(windows)]
pub(crate) fn links(path: &Path) -> Vec<PathBuf> {
    vec![path.to_owned()]
}

/// What an approval rests on: what each word the action named resolved to
/// when it was reviewed, and what the reviewer saw of the files.
#[derive(Clone, Debug, Default)]
pub(crate) struct Pins {
    resolutions: Vec<(String, Option<PathBuf>)>,
    /// The identity of each named file, readable or not.
    ids: BTreeMap<PathBuf, FileId>,
    shells: BTreeMap<PathBuf, String>,
    receipts: Vec<Receipt>,
    /// Why what the reviewer saw cannot be pinned.
    broken: Option<String>,
}
impl Pins {
    /// The receipts among `seen` for files of `referenced`, by the paths it
    /// names them by.
    pub(crate) fn new(referenced: &Referenced, seen: impl IntoIterator<Item = Receipt>) -> Self {
        let mut pins = Self {
            resolutions: referenced.resolutions.clone(),
            ids: referenced.ids(),
            shells: referenced.shells.clone(),
            broken: referenced.unpinnable.clone(),
            ..Self::default()
        };
        for receipt in seen {
            if !referenced.files.contains_key(&receipt.path) {
                continue;
            }
            match pins.receipts.iter().find(|r| r.path == receipt.path) {
                Some(pinned) if pinned.hash != receipt.hash => {
                    pins.broken = Some(format!(
                        "{} changed while the safety review read it",
                        receipt.path.display()
                    ));
                }
                Some(_) => {}
                None => pins.receipts.push(receipt),
            }
        }
        pins
    }
    pub(crate) fn is_empty(&self) -> bool {
        self.receipts.is_empty() && self.broken.is_none() && self.resolutions.is_empty()
    }
    /// Why the approval no longer holds for the action now naming `now`.
    pub(crate) fn broken(&self, now: impl FnOnce() -> Referenced) -> Option<String> {
        if let Some(broken) = &self.broken {
            return Some(broken.clone());
        }
        if let Some(changed) = self.receipts.iter().find(|r| !r.unchanged()) {
            return Some(format!(
                "{} changed or disappeared after the safety review read it",
                changed.path.display()
            ));
        }
        // Also a named file that did not exist, or was not one, when the
        // review began: whatever the review read of it later is not pinned.
        if self.resolutions.is_empty() {
            return None;
        }
        let now = now();
        // The same paths, and the same files there (no inode put in place
        // under another name the review could read).
        (now.resolutions != self.resolutions || now.ids() != self.ids || now.shells != self.shells)
            .then(|| "the files this command names are not the ones the safety review saw".into())
    }
}

#[cfg(all(test, unix))]
mod tests;
