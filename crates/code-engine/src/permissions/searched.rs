//! Whether a recursive search could print a credential. Decided on more than
//! rg or the grep tool may open: an ignore rule never excuses a file, and one
//! that could let hidden entries in makes them count. A change between the
//! proof and the search is not seen.
use super::credential_path;
use crate::tools::ignore_files;
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// More entries than this, or a longer walk, fails closed.
const MAX_ENTRIES: usize = 200_000;
const MAX_TIME: Duration = Duration::from_millis(500);

type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// No environment variable adds options (`--pre`, `--hidden`, `-r`) to the
/// search program.
pub(super) fn takes_no_options_from(program: &str, env: Env) -> bool {
    match program {
        "rg" => env("RIPGREP_CONFIG_PATH").is_none(),
        "grep" => env("GREP_OPTIONS").is_none(),
        _ => true,
    }
}

/// No file that a search of `root` may open looks like a credential.
pub(super) fn holds_no_credentials(root: &Path, env: Env) -> bool {
    if cfg!(windows) {
        // Git's external configuration can redirect an otherwise local walk.
        return false;
    }
    let Ok(meta) = std::fs::metadata(root) else {
        return false;
    };
    if credential_path(root) {
        return false;
    }
    if !meta.is_dir() {
        return meta.is_file();
    }
    let mut walk = Walk {
        seen: 0,
        deadline: Instant::now() + MAX_TIME,
    };
    match walk.scan(root, false, env) {
        Scan::HiddenToo => matches!(walk.scan(root, true, env), Scan::Clean),
        scan => matches!(scan, Scan::Clean),
    }
}

enum Scan {
    Clean,
    Refused,
    /// An ignore rule could let hidden entries in.
    HiddenToo,
}

struct Walk {
    seen: usize,
    deadline: Instant,
}

impl Walk {
    fn scan(&mut self, root: &Path, hidden: bool, env: Env) -> Scan {
        let Ok(canonical) = std::fs::canonicalize(root) else {
            return Scan::Refused;
        };
        match personal_files(env) {
            Ok(files) => match ignored_by(files, hidden) {
                Scan::Clean => {}
                scan => return scan,
            },
            Err(_) => return Scan::Refused,
        }
        // A directory's rules apply together with those of all its parents.
        for dir in canonical.ancestors().skip(1) {
            match ignored_by(rule_files(dir), hidden) {
                Scan::Clean => {}
                scan => return scan,
            }
        }
        let mut pending = vec![root.to_owned()];
        while let Some(dir) = pending.pop() {
            if Instant::now() > self.deadline {
                return Scan::Refused;
            }
            match ignored_by(rule_files(&dir), hidden) {
                Scan::Clean => {}
                scan => return scan,
            }
            let Ok(entries) = std::fs::read_dir(&dir) else {
                return Scan::Refused;
            };
            for entry in entries {
                self.seen += 1;
                if self.seen > MAX_ENTRIES || Instant::now() > self.deadline {
                    return Scan::Refused;
                }
                let Ok((entry, kind)) = entry.and_then(|e| e.file_type().map(|kind| (e, kind)))
                else {
                    return Scan::Refused;
                };
                let name = entry.file_name();
                if !hidden && is_hidden(&name) {
                    continue;
                }
                if credential_path(&entry.path()) {
                    return Scan::Refused;
                }
                if kind.is_dir() {
                    pending.push(entry.path());
                }
            }
        }
        Scan::Clean
    }
}

fn is_hidden(name: &OsStr) -> bool {
    name.as_encoded_bytes().starts_with(b".")
}

/// The files whose rules rg applies to `dir` and below.
fn rule_files(dir: &Path) -> Vec<PathBuf> {
    let mut files = ignore_files::opened_in(dir);
    files.push(dir.join(".rgignore"));
    files
}

/// Refused if a search could block on one of the rule files.
fn ignored_by(files: Vec<PathBuf>, hidden: bool) -> Scan {
    for file in files {
        // Relative to wherever rg runs.
        if file.is_relative() {
            if hidden {
                continue;
            }
            return Scan::HiddenToo;
        }
        match ignore_files::read_small(&file) {
            // Any `!` counts: a whitelist rule has one.
            Ok(Some(rules)) if !hidden && rules.contains(&b'!') => return Scan::HiddenToo,
            Ok(_) => {}
            Err(_) => return Scan::Refused,
        }
    }
    Scan::Clean
}

/// The path a git configuration line sets as `core.excludesFile`, if it is
/// written plainly: rg reads more forms than git.
fn excludes_file(line: &str, home: Option<&str>) -> Option<PathBuf> {
    let (key, value) = line.split_once('=')?;
    let value = value.trim_ascii();
    let value = value.strip_prefix('"').unwrap_or(value);
    let value = value.strip_suffix('"').unwrap_or(value);
    let plain = key.trim().eq_ignore_ascii_case("excludesfile")
        && value.chars().all(|c| c.is_ascii_graphic() && c != '"');
    // Every `~` becomes the home directory, as in rg.
    plain.then(|| value.replace('~', home.unwrap_or_default()).into())
}

/// The user's own ignore files, an empty path for one not known, wherever any version of rg looks for them.
fn personal_files(env: Env) -> anyhow::Result<Vec<PathBuf>> {
    let path = |name| {
        env(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let home = path("HOME")
        .or_else(std::env::home_dir)
        .filter(|home| home.is_absolute());
    let home_text = home.as_deref().map(Path::to_string_lossy);
    let config: Vec<_> = path("XDG_CONFIG_HOME")
        .into_iter()
        .chain(home.iter().map(|home| home.join(".config")))
        .map(|dir| dir.join("git"))
        .collect();
    let mut files: Vec<_> = config.iter().map(|dir| dir.join("ignore")).collect();
    if home.is_none() {
        files.push(PathBuf::new());
    }
    let settings = ["GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"]
        .into_iter()
        .filter_map(path)
        .chain([PathBuf::from("/etc/gitconfig")])
        .chain(home.iter().map(|home| home.join(".gitconfig")))
        .chain(config.iter().map(|dir| dir.join("config")));
    for setting in settings {
        if setting.is_relative() {
            files.push(setting);
            continue;
        }
        let text = ignore_files::read_small(&setting)?.unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        for line in text.lines() {
            if line.to_ascii_lowercase().contains("excludesfile") {
                files.push(excludes_file(line, home_text.as_deref()).unwrap_or_default());
            }
        }
    }
    Ok(files)
}

#[cfg(all(test, unix))]
#[path = "searched_tests.rs"]
mod tests;
