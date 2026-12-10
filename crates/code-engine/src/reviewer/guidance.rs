//! The AGENTS.md files a review is shown: the repository's, untrusted, and the
//! user's own global one. Every one is read by [`read`], under the same limits.
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// A guidance file shown to a review: where it is, and its text.
pub(super) type Guidance = (PathBuf, String);

/// A guidance file over this size is not shown.
const MAX_GUIDANCE_BYTES: usize = 128 * 1024;

/// The repository-root and cwd AGENTS.md, when they really lie in the
/// repository and are no credential store.
fn project(cwd: &Path, root: &Path) -> Vec<Guidance> {
    let mut paths = vec![root.join("AGENTS.md")];
    let project = cwd.join("AGENTS.md");
    if !paths.contains(&project) {
        paths.push(project);
    }
    #[cfg(unix)]
    let roots = [cwd.to_owned(), root.to_owned()];
    #[cfg(unix)]
    let is_credential = |name: &Path| crate::permissions::credential_below(&roots, name);
    // Use the path-only denylist on Windows to keep this check free of filesystem probes.
    #[cfg(windows)]
    let is_credential = crate::permissions::credential_path;
    let inside = |path: &Path| path.starts_with(cwd) || path.starts_with(root);
    paths
        .into_iter()
        .filter_map(|path| {
            #[cfg(unix)]
            let resolve = |path: &Path| {
                crate::paths::Resolver::new(cwd.to_owned())
                    .resolve(path.to_str()?)
                    .ok()
            };
            #[cfg(windows)]
            let resolve = |path: &Path| crate::paths::existing(path).ok();
            read(&path, resolve, &inside, &is_credential)
        })
        .collect()
}

/// What a review is shown: the user's own global AGENTS.md, and the
/// repository's ones apart from it. A home that is the repository holds both;
/// its AGENTS.md then counts as the user's, as it does in the agents' prompt.
pub(super) fn load(
    cwd: &Path,
    root: &Path,
    home: Option<&Path>,
    session: &BTreeMap<PathBuf, Option<String>>,
) -> (Option<Guidance>, Vec<Guidance>) {
    let user = home.and_then(|home| user(home, session));
    let mut project = project(cwd, root);
    project.retain(|(path, _)| user.as_ref().is_none_or(|(own, _)| own != path));
    (user, project)
}

/// The user's global AGENTS.md the session's agents were started with, while
/// it is unchanged: `session` holds the hashes their prompt froze, and the
/// first candidate ([`crate::context::global_agents_candidates`]) frozen
/// present is the one their prompt carries. Changed, removed or replaced by
/// another candidate since, by anyone, it is not the user's word for this
/// session. Wherever its links lead, never a credential store or a kernel view.
fn user(home: &Path, session: &BTreeMap<PathBuf, Option<String>>) -> Option<Guidance> {
    let (path, frozen) = crate::context::global_agents_candidates(home)
        .into_iter()
        .find_map(|path| Some((path.clone(), session.get(&path)?.clone()?)))?;
    let (resolved, text) = read(
        &path,
        |path| crate::paths::existing(path).ok(),
        &|_| true,
        &crate::permissions::credential_path,
    )?;
    (crate::context::digest(text.as_bytes()) == *frozen).then_some((resolved, text))
}

/// `path` as resolved by `resolve`, when it and where it really is are
/// `inside`, neither they nor any name it has on the way is a credential store
/// (`AGENTS.md -> .env`) or a kernel view, it has one hard link and is at most [`MAX_GUIDANCE_BYTES`]. What is
/// read is what was checked: opened at the resolved path, not through a link.
fn read(
    path: &Path,
    resolve: impl FnOnce(&Path) -> Option<PathBuf>,
    inside: &dyn Fn(&Path) -> bool,
    is_credential: &dyn Fn(&Path) -> bool,
) -> Option<Guidance> {
    #[cfg(unix)]
    {
        let meta = crate::paths::metadata(path).ok()?;
        if !meta.is_file() || meta.len() > MAX_GUIDANCE_BYTES as u64 {
            return None;
        }
    }
    let resolved = resolve(path)?;
    if !inside(&resolved) {
        return None;
    }
    #[cfg(unix)]
    let mut names = crate::permissions::referenced::links(path);
    #[cfg(windows)]
    let mut names = vec![path.to_owned()];
    names.push(resolved.clone());
    // A kernel view on the way (`~/.agents -> /proc/self/cwd`) is no one's
    // guidance, wherever it ends.
    #[cfg(unix)]
    let kernel = crate::permissions::referenced::kernel;
    #[cfg(windows)]
    let kernel = |_: &Path| false;
    if names.iter().any(|name| is_credential(name) || kernel(name)) {
        return None;
    }
    let file = crate::file_text::open_nofollow(&resolved).ok()?;
    let opened = file.metadata().ok()?;
    let real = crate::paths::opened_path(&file)?;
    #[cfg(unix)]
    let links = opened.nlink();
    #[cfg(windows)]
    let links = crate::windows_fs::hard_links(&file).ok()?;
    if !opened.is_file()
        || opened.len() > MAX_GUIDANCE_BYTES as u64
        || links != 1
        || !inside(&real)
        || is_credential(&real)
        || kernel(&real)
    {
        return None;
    }
    let text = crate::file_text::read_opened(file, MAX_GUIDANCE_BYTES).ok()?;
    Some((resolved, text))
}

#[cfg(test)]
mod tests;
