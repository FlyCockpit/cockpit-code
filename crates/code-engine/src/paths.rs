//! One resolver for execution and policy, including HOME and symlinked ancestors.
use anyhow::{Context, Result, bail};
use std::path::{Component, Path, PathBuf};
#[derive(Clone)]
pub struct Resolver {
    pub cwd: PathBuf,
    home: Option<PathBuf>,
}
impl Resolver {
    pub fn new(cwd: PathBuf) -> Self {
        Self {
            cwd,
            home: std::env::var_os("HOME").map(PathBuf::from),
        }
    }
    pub fn resolve(&self, raw: &str) -> Result<PathBuf> {
        let literal = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            self.cwd.join(raw)
        };
        let cleaned;
        let raw = if literal.exists() {
            raw
        } else {
            cleaned = normalize(raw)?;
            &cleaned
        };
        let expanded = if raw == "~" {
            self.home.clone().context("HOME is not set")?
        } else if let Some(tail) = raw.strip_prefix("~/") {
            self.home.as_ref().context("HOME is not set")?.join(tail)
        } else if raw.starts_with('~') {
            bail!("~user paths are unsupported; use an absolute path")
        } else {
            PathBuf::from(raw)
        };
        let absolute = if expanded.is_absolute() {
            // Salvage only a unique existing suffix inside cwd. Never redirect
            // a real absolute target or guess a destination for a new file.
            if !expanded.exists()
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
        walk(&absolute)
    }
    /// The path the shell opens for an argv word it already expanded: joined
    /// to cwd, `..` applied after resolving symlinked prefixes. Unlike
    /// [`Self::resolve`] it strips no quotes, expands no `~` and salvages no
    /// suffix, so permission checks see the file the program would open.
    pub fn resolve_literal(&self, word: &str) -> Result<PathBuf> {
        walk(&self.cwd.join(word))
    }
    pub fn validate(&self, path: &Path) -> Result<()> {
        if self.resolve(path.to_str().context("path is not UTF-8")?)? != path {
            bail!("prepared path changed; retry the operation");
        }
        Ok(())
    }
}

/// Lexical walk that resolves each existing symlinked prefix before `..`.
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

/// Whether a path is credential-shaped: a part names a key or credential
/// store (`.ssh`, `.aws`, `.config/gh`, keychains, browser profiles), an
/// `.env` file, an `id_rsa`/`id_ed25519` key or a `.pem` file. Every tool's
/// permission rule shares this one definition.
pub(crate) fn credential_path(path: &Path) -> bool {
    let parts = path
        .components()
        .map(|c| c.as_os_str().to_string_lossy().to_ascii_lowercase())
        .collect::<Vec<_>>();
    parts.iter().any(|p| {
        [
            ".ssh",
            ".aws",
            "keychains",
            ".mozilla",
            "firefox",
            "chromium",
            "chrome",
        ]
        .contains(&p.as_str())
            || p.starts_with(".env")
            || p == "id_ed25519"
            || p == "id_rsa"
            || p.ends_with(".pem")
    }) || parts.windows(2).any(|p| p[0] == ".config" && p[1] == "gh")
}

/// Whether a file a walk found under `root` (a search, the code index, a
/// subscription) must be left out: it is credential-shaped and `root` is
/// not. A credential-shaped root already needed approval for the walk.
pub(crate) fn credential_result(root: &Path, path: &Path) -> bool {
    !credential_path(root) && credential_path(path)
}

/// Whether a file is credential-shaped by its name or by what a symlink
/// makes it open.
pub(crate) fn credential_file(path: &Path) -> bool {
    credential_path(path) || std::fs::canonicalize(path).is_ok_and(|real| credential_path(&real))
}
/// Whether a file the engine reads by itself (prompt sources, reviewer
/// guidance) opens a credential-shaped file. A symlink counts by its whole
/// target (`AGENTS.md -> .env`, `AGENTS.md -> credentials` inside `~/.aws`);
/// a plain file only by its own name, so a project that lives under a
/// credential-shaped directory (`chromium/`) still reads its own AGENTS.md.
pub(crate) fn credential_redirect(path: &Path) -> bool {
    let (Some(name), Ok(real)) = (path.file_name(), std::fs::canonicalize(path)) else {
        return false;
    };
    let dir = path
        .parent()
        .map(|dir| std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_owned()))
        .unwrap_or_default();
    if real == dir.join(name) {
        credential_path(Path::new(name))
    } else {
        credential_path(&real)
    }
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
