//! The system's temporary directories.
use super::{owned, resolve};
use std::path::{Path, PathBuf};

pub(super) struct Temp {
    /// Symlinks resolved.
    roots: Vec<PathBuf>,
    /// Cockpit Code's own directories, resolved: never part of one.
    own: Vec<PathBuf>,
}
impl Temp {
    /// Those of `candidates` that hold neither the project nor anything else
    /// worth protecting.
    pub(super) fn new(candidates: Vec<PathBuf>, own: Vec<PathBuf>, project: &Path) -> Self {
        let own: Vec<_> = own.iter().map(|dir| resolve(dir)).collect();
        let home = code_config::user_home();
        let sensitive: Vec<_> = sensitive(home.as_deref())
            .iter()
            .map(|dir| resolve(dir))
            .collect();
        let mut roots: Vec<_> = candidates
            .iter()
            .filter(|dir| dir.is_absolute())
            .filter_map(|dir| std::fs::canonicalize(dir).ok())
            .filter(|root| {
                !project.starts_with(root)
                    && !sensitive.iter().any(|dir| dir.starts_with(root))
                    && owned::anchored(root)
                    && !own.iter().any(|dir| root.starts_with(dir))
            })
            .collect();
        roots.sort();
        roots.dedup();
        Self { roots, own }
    }
    pub(super) fn own(&self) -> &[PathBuf] {
        &self.own
    }
    pub(super) fn roots(&self) -> &[PathBuf] {
        &self.roots
    }
    /// The root a resolved target may be written in.
    pub(super) fn root_of(&self, target: &Path) -> Option<&Path> {
        self.inside(target)
            .filter(|root| owned::can_write(root, target))
    }
    fn inside(&self, target: &Path) -> Option<&Path> {
        if self.own.iter().any(|dir| target.starts_with(dir)) {
            return None;
        }
        self.roots
            .iter()
            .map(PathBuf::as_path)
            .find(|root| target.starts_with(root))
    }
    /// Whether a symlink in a root, on the way `named` takes, leads out of
    /// every root (including into Cockpit Code's own directories). Symlinks
    /// inside Cockpit Code's own directories are handled by their own rules.
    #[cfg(unix)]
    pub(super) fn escapes(&self, named: &Path) -> bool {
        let inside = |path: &Path| self.inside(path).is_some();
        let mut at = PathBuf::new();
        for part in named.components() {
            if part == std::path::Component::ParentDir {
                at.pop();
                continue;
            }
            let within = inside(&at);
            at.push(part);
            let Ok(meta) = std::fs::symlink_metadata(&at) else {
                continue;
            };
            let real = std::fs::canonicalize(&at);
            if within && meta.is_symlink() && !real.as_ref().is_ok_and(|real| inside(real)) {
                return true;
            }
            if let Ok(real) = real {
                at = real;
            }
        }
        false
    }
}
/// A root that is one of these, or holds one, is no temporary directory.
fn sensitive(home: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [
        "/",
        "/Applications",
        "/Library",
        "/System",
        "/Users",
        "/bin",
        "/boot",
        "/dev",
        "/etc",
        "/home",
        "/lib",
        "/opt",
        "/proc",
        "/root",
        "/run",
        "/sbin",
        "/srv",
        "/sys",
        "/usr",
        "/var/lib",
        "/var/log",
        "/var/run",
        "/var/db",
    ]
    .map(PathBuf::from)
    .into();
    if let Some(home) = home {
        for name in [
            ".ssh", ".aws", ".gnupg", ".config", ".local", ".cargo", ".mozilla", "Library",
            ".agents",
        ] {
            dirs.push(home.join(name));
        }
        dirs.push(home.to_owned());
    }
    dirs
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn private_dirs(base: &Path, names: &[&str]) {
        for dir in names.iter().map(|name| base.join(name)) {
            std::fs::create_dir_all(dir).unwrap();
        }
        // Whatever the umask, nobody else can replace anything below.
        for dir in std::iter::once(base.to_owned()).chain(names.iter().flat_map(|name| {
            base.join(name)
                .ancestors()
                .take_while(|dir| *dir != base)
                .map(Path::to_owned)
                .collect::<Vec<_>>()
        })) {
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn directories_that_hold_something_worth_protecting_are_not_roots() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        private_dirs(&base, &["tmp", "project/tmp", "state/tmp", "real"]);
        symlink(base.join("real"), base.join("linked")).unwrap();
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let candidates = vec![
            "/".into(),
            "/etc".into(),
            "/var".into(),
            "relative".into(),
            home.clone(),
            home.join(".config"),
            base.clone(),
            base.join("project"),
            base.join("missing"),
            base.join("state/tmp"),
            base.join("tmp"),
            base.join("linked"),
            base.join("project/tmp"),
        ];
        let roots = Temp::new(candidates, vec![base.join("state")], &base.join("project"));
        assert_eq!(
            roots.roots(),
            [
                base.join("project/tmp"),
                base.join("real"),
                base.join("tmp")
            ]
        );
    }

    #[test]
    fn own_state_below_a_root_and_symlinks_out_of_it_are_excluded() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().canonicalize().unwrap();
        private_dirs(&base, &["tmp/state", "tmp/dir", "project", "outside"]);
        let tmp = base.join("tmp");
        symlink(&tmp, base.join("alias")).unwrap();
        symlink(base.join("outside"), tmp.join("out")).unwrap();
        symlink(tmp.join("dir"), tmp.join("in")).unwrap();
        symlink(base.join("outside"), tmp.join("state/out")).unwrap();
        symlink(tmp.join("state"), tmp.join("into-own")).unwrap();
        let dirs = Temp::new(
            vec![base.join("alias")],
            vec![tmp.join("state")],
            &base.join("project"),
        );
        assert_eq!(dirs.root_of(&tmp.join("dir/new")), Some(tmp.as_path()));
        assert_eq!(dirs.root_of(&tmp.join("state/cache/new")), None);
        assert_eq!(dirs.root_of(&base.join("tmp-evil/new")), None);
        let escapes = |named: PathBuf| dirs.escapes(&named);
        for root in [&tmp, &base.join("alias")] {
            assert!(escapes(root.join("out/new")));
            assert!(escapes(root.join("dir/../out/new")));
            assert!(escapes(root.join("into-own/new")));
            assert!(!escapes(root.join("state/out/new")));
            assert!(!escapes(root.join("in/new")));
            assert!(!escapes(root.join("new")));
            // `..` after the link does not hide it.
            assert!(escapes(root.join("out/../project/new")));
            assert!(!escapes(root.join("in/../new")));
            // Leaves by name: an ordinary outside path.
            assert!(!escapes(root.join("../outside/new")));
        }
    }
}
