use crate::{ConfigError, Result};
use serde::Serialize;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Serialize)]
pub struct Directories {
    pub config: PathBuf,
    pub data: PathBuf,
    pub cache: PathBuf,
}
impl Directories {
    /// Resolve once at startup. No directories are created as a side effect.
    pub fn resolve() -> Result<Self> {
        if let Some(root) = env::var_os("COCKPIT_CODE_HOME").filter(|s| !s.is_empty()) {
            let root = PathBuf::from(root);
            return Ok(Self {
                config: root.clone(),
                data: root.clone(),
                cache: root.join("cache"),
            });
        }
        let home = user_home().ok_or(ConfigError::NoHome)?;
        let xdg = home.join(".config").is_dir();
        let fallback = home.join(".cockpit-code");
        let resolve = |var: &str, default: &str, fallback: PathBuf| {
            env::var_os(var)
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
                .map(|p| p.join("cockpit-code"))
                .unwrap_or_else(|| {
                    if xdg {
                        home.join(default).join("cockpit-code")
                    } else {
                        fallback
                    }
                })
        };
        Ok(Self {
            config: resolve("XDG_CONFIG_HOME", ".config", fallback.clone()),
            data: resolve("XDG_DATA_HOME", ".local/share", fallback.clone()),
            cache: resolve("XDG_CACHE_HOME", ".cache", fallback.join("cache")),
        })
    }
    /// Default config directories that hold provider files but are not the
    /// one in use.
    pub fn unread_configs(&self) -> Vec<PathBuf> {
        user_home().map_or_else(Vec::new, |home| self.unread_under(&home))
    }
    pub(crate) fn unread_under(&self, home: &Path) -> Vec<PathBuf> {
        let real = |path: &Path| fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        [
            home.join(".config/cockpit-code"),
            home.join(".cockpit-code"),
        ]
        .into_iter()
        .filter(|dir| real(dir) != real(&self.config))
        .filter(|dir| {
            fs::read_dir(dir.join("providers")).is_ok_and(|files| {
                files
                    .flatten()
                    .any(|file| file.path().extension().is_some_and(|e| e == "json"))
            })
        })
        .collect()
    }
}

/// The home directory used for configuration and user-owned guidance. Only an
/// absolute `HOME` counts: an empty or relative one would name files in
/// whatever directory the process runs in.
pub fn user_home() -> Option<PathBuf> {
    let home = env::var_os("HOME").map(PathBuf::from);
    #[cfg(windows)]
    let home = home
        .filter(|home| home.is_absolute())
        .or_else(env::home_dir);
    home.filter(|home| home.is_absolute())
}
