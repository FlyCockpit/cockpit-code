//! Paths no model is shown the contents of by a name it did not choose: the
//! credential denylist (key stores, cloud and tool logins, keychains, browser
//! profiles), the kernel's views, and the names a path takes on the way
//! through its links. A leaf: everything that guards a read uses it.
use std::path::{Path, PathBuf};

/// [`credential_path`] for a path below one of `roots` by its names below
/// it, so a directory the roots lie in never makes all of them look like a
/// credential store; any other path whole.
pub(crate) fn credential_below(roots: &[PathBuf], path: &Path) -> bool {
    credential_below_as(roots, path, holds_home(roots))
}
/// Whether one of `roots` holds the home directory (as it is now), and with it
/// the user's browser profiles.
pub(crate) fn holds_home(roots: &[PathBuf]) -> bool {
    let home = code_config::user_home();
    let homes = home
        .iter()
        .flat_map(|home| [Some(home.clone()), crate::paths::existing(home).ok()]);
    let homes: Vec<PathBuf> = homes.flatten().collect();
    homes.iter().any(|home| {
        roots.iter().any(|root| {
            home.starts_with(root)
                || crate::paths::existing(root).is_ok_and(|root| home.starts_with(root))
        })
    })
}
/// [`credential_below`], with whether the roots hold the home directory
/// decided already (`holds_home`), so a frozen decision stays as it was.
pub(crate) fn credential_below_as(roots: &[PathBuf], path: &Path, holds_home: bool) -> bool {
    // Below the outermost root: a root may itself lie in a credential store.
    let below = roots
        .iter()
        .filter_map(|root| path.strip_prefix(root).ok())
        .max_by_key(|below| below.components().count());
    // A root inside a secret store (`~/.aws`) keeps it one; only the
    // profile-directory names are left to the project. A root that holds the
    // home directory holds the profiles themselves: no exception there.
    match below {
        Some(below) if !holds_home => {
            credential_names(below, false) || credential_names(path, false)
        }
        _ => credential_path(path),
    }
}
/// The one credential denylist: key stores, cloud and tool logins, keychains
/// and browser profiles. Paths in it are never static reads, and the safety
/// reviewer never reads them as files an action names.
pub(crate) fn credential_path(path: &Path) -> bool {
    credential_names(path, true)
}

/// Whether a file a walk found under `root` (a search, the code index, a
/// subscription) must be left out: it is credential-shaped and `root` is
/// not. A credential-shaped root already needed approval for the walk.
pub(crate) fn credential_result(root: &Path, path: &Path) -> bool {
    !credential_path(root) && credential_path(path)
}

/// Whether a file is credential-shaped by its name, any intermediate symlink
/// hop, or what its symlinks make it open.
pub(crate) fn credential_file(path: &Path) -> bool {
    links(path).iter().any(|p| credential_path(p))
        || crate::paths::existing(path).is_ok_and(|real| credential_path(&real))
}

/// Whether a file the engine reads by itself (prompt sources, reviewer
/// guidance) opens a credential-shaped file. A symlink counts by its whole
/// target and any intermediate hop (`AGENTS.md -> .env`, `alias -> .ssh -> dir`,
/// `AGENTS.md -> credentials` inside `~/.aws`); a plain file only by its own
/// name, so a project that lives under a credential-shaped directory
/// (`chromium/`) still reads its own AGENTS.md.
pub(crate) fn credential_redirect(path: &Path) -> bool {
    let (Some(name), Ok(real)) = (path.file_name(), crate::paths::existing(path)) else {
        return false;
    };
    let hops = links(path);
    // A symlink on any ancestor or the file itself entering or passing through
    // a credential store.
    if !credential_path(path)
        && (credential_path(&real) || hops.iter().skip(1).any(|hop| credential_path(hop)))
    {
        return true;
    }
    let dir = path
        .parent()
        .map(|dir| crate::paths::existing(dir).unwrap_or_else(|_| dir.to_owned()))
        .unwrap_or_default();
    if real == dir.join(name) {
        credential_path(Path::new(name))
    } else {
        credential_path(&real) || hops.iter().skip(1).any(|hop| credential_path(hop))
    }
}
/// [`credential_path`], with browser profile directory names counted only if
/// `profiles`: in a project those names are its own source directories.
fn credential_names(path: &Path, profiles: bool) -> bool {
    let parts = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect::<Vec<_>>();
    parts.iter().any(|p| {
        // Browser profile directories; in a project these names are its own
        // source directories. `credentials` (Cockpit Code's own tokens among
        // them), keychains and keyrings count wherever they are.
        let browser = [
            "firefox",
            "chromium",
            "chrome",
            "google-chrome",
            "bravesoftware",
            "microsoft edge",
            "microsoft-edge",
        ];
        (profiles && browser.contains(&p.as_str()))
            || [
                "keychains",
                "keyrings",
                "credentials",
                ".mozilla",
                ".ssh",
                ".aws",
                ".gnupg",
                ".kube",
                ".azure",
                ".password-store",
                ".netrc",
                "_netrc",
                ".git-credentials",
                ".pgpass",
                ".npmrc",
                ".pypirc",
                ".vault-token",
                ".credentials.json",
                "credentials.toml",
                "credentials.tfrc.json",
            ]
            .contains(&p.as_str())
            || p.starts_with(".credential-")
            || p.starts_with(".env")
            || [
                "id_rsa",
                "id_dsa",
                "id_ecdsa",
                "id_ed25519",
                "id_ecdsa_sk",
                "id_ed25519_sk",
            ]
            .contains(&p.as_str())
            || p.ends_with(".pem")
            || p.ends_with(".key")
            || p.ends_with(".p12")
            || p.ends_with(".pfx")
            || p.ends_with(".keychain")
            || p.ends_with(".keychain-db")
    }) || parts.windows(2).any(|p| {
        matches!(
            (p[0].as_str(), p[1].as_str()),
            (
                ".config",
                "gh" | "gcloud" | "hub" | "op" | "doctl" | "github-copilot"
            ) | (".codex" | "opencode", "auth.json")
                | (".gemini", "oauth_creds.json")
                | (".grok", "user-settings.json")
                | (".docker", "config.json")
                | (
                    "application support",
                    "google" | "firefox" | "bravesoftware"
                )
                | ("library", "cookies")
        )
    })
}

#[cfg(unix)]
/// Whether `path`, or a directory on its way, is one of the kernel's views
/// (`/proc`, `/dev`, `/sys`) as spelled or resolved: `/proc/self` there is
/// this process, not the command's.
pub(crate) fn kernel(path: &Path) -> bool {
    let under = |path: &Path| {
        ["/proc", "/dev", "/sys"]
            .iter()
            .any(|dir| path.starts_with(dir))
    };
    path.ancestors()
        .any(|dir| under(dir) || std::fs::canonicalize(dir).is_ok_and(|real| under(&real)))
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
