//! The AGENTS.md files a review is shown: the repository's, untrusted, and the
//! user's own global one. Every one is read by the one loader,
//! [`agents_md::read`], under the reviewer's size limit.
use crate::agents_md::{self, Loaded, Refusal, Scope};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

/// A guidance file shown to a review: where it is, and its text.
pub(crate) type Guidance = (PathBuf, String);
/// An AGENTS.md a review was not shown, and why.
pub(crate) type Refused = (PathBuf, Refusal);

/// A guidance file over this size is not shown.
const MAX_GUIDANCE_BYTES: usize = 128 * 1024;

/// The repository-root and cwd AGENTS.md the loader shows, under `scope`.
fn project(scope: &Scope, refused: &mut Vec<Refused>) -> Vec<Guidance> {
    let Scope::Project { cwd, root, .. } = scope else {
        return vec![];
    };
    let mut paths = vec![root.join("AGENTS.md")];
    let project = cwd.join("AGENTS.md");
    if !paths.contains(&project) {
        paths.push(project);
    }
    paths
        .into_iter()
        .filter_map(|path| shown(&path, scope, refused))
        .collect()
}

/// What a review is shown: the user's own global AGENTS.md, and the
/// repository's ones apart from it, and what it was not shown, each under the
/// scope the session froze (`project`, `global`). A home that is the
/// repository holds both; its AGENTS.md then counts as the user's, as it does
/// in the agents' prompt.
pub(crate) fn load(
    project: &Scope,
    global: Option<&Scope>,
    session: &BTreeMap<PathBuf, Option<String>>,
) -> (Option<Guidance>, Vec<Guidance>, Vec<Refused>) {
    let mut refused = vec![];
    let user = global.and_then(|scope| user(scope, session, &mut refused));
    let mut project = self::project(project, &mut refused);
    project.retain(|(path, _)| user.as_ref().is_none_or(|(own, _)| own != path));
    (user, project, refused)
}

/// The user's global AGENTS.md the session's agents were started with, while
/// it is unchanged: `session` holds the hashes their prompt froze, and the
/// first candidate ([`agents_md::global_candidates`]) frozen present is the
/// one their prompt carries. Changed, removed or replaced by another
/// candidate since, by anyone, it is not the user's word for this session.
fn user(
    scope: &Scope,
    session: &BTreeMap<PathBuf, Option<String>>,
    refused: &mut Vec<Refused>,
) -> Option<Guidance> {
    let Scope::Global { home, .. } = scope else {
        return None;
    };
    let (path, frozen) = agents_md::global_candidates(home)
        .into_iter()
        .find_map(|path| Some((path.clone(), session.get(&path)?.clone()?)))?;
    let (resolved, text) = shown(&path, scope, refused)?;
    (crate::context::digest(text.as_bytes()) == *frozen).then_some((resolved, text))
}

/// The AGENTS.md at `path` if the loader shows it; else noted in `refused`.
fn shown(path: &Path, scope: &Scope, refused: &mut Vec<Refused>) -> Option<Guidance> {
    match agents_md::read(path, scope, MAX_GUIDANCE_BYTES) {
        Loaded::Shown { path, text } => Some((path, text)),
        Loaded::Absent => None,
        Loaded::Refused(refusal) => {
            refused.push((path.to_owned(), refusal));
            None
        }
    }
}

#[cfg(test)]
mod tests;
