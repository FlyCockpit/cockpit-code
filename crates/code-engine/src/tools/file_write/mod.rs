//! Check scoped write paths and stage files with their platform access policy.
mod data_syntax;
use super::Space;
#[cfg(windows)]
use super::hash;
use anyhow::{Context, Result, bail};
pub(super) use data_syntax::check as check_syntax;
#[cfg(unix)]
use std::fs;
#[cfg(windows)]
use std::io::Read;
use std::path::Path;

/// The space a write was authorized in still holds `path`.
pub(super) fn check_space(space: Option<&Space>, path: &Path) -> Result<()> {
    if space.is_some_and(|space| !space.holds(path)) {
        bail!("prepared path changed; retry the operation");
    }
    Ok(())
}
#[cfg(unix)]
pub(super) type StagedFile = tempfile::NamedTempFile;
#[cfg(windows)]
pub(super) use code_config::windows_acl::StagedFile;

pub(super) fn stage_file(
    space: Option<&Space>,
    path: &Path,
    expected: Option<&[u8]>,
) -> Result<StagedFile> {
    check_space(space, path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let parent = path.parent().context("path has no parent")?;
        match space {
            Some(space) => space.create_parents(path)?,
            None => fs::create_dir_all(parent)?,
        }
        // Match the ordinary 0666 & !umask mode for new files.
        let stage = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o666))
            .tempfile_in(parent)?;
        if expected.is_some() {
            stage
                .as_file()
                .set_permissions(fs::metadata(path)?.permissions())?;
        }
        Ok(stage)
    }
    #[cfg(windows)]
    {
        let destination = code_config::windows_acl::Destination::new(path, true)?;
        let original = if let Some(expected) = expected {
            let original = destination
                .capture(false)?
                .context("file changed during approval/preparation; read it again")?;
            const MAX: u64 = 32 * 1024 * 1024;
            let mut bytes = Vec::new();
            original.file().take(MAX + 1).read_to_end(&mut bytes)?;
            if bytes.len() as u64 > MAX || hash(&bytes).as_slice() != expected {
                bail!("file changed during approval/preparation; read it again");
            }
            Some(original)
        } else {
            None
        };
        Ok(destination.stage(original, None)?)
    }
}

pub(super) fn publish_file(temp: StagedFile, path: &Path, expected: Option<&[u8]>) -> Result<()> {
    #[cfg(unix)]
    match expected {
        Some(expected) => {
            if super::hash(&super::read_bytes(path)?).as_slice() != expected {
                bail!("file changed during approval/preparation; read it again");
            }
            temp.persist(path).map_err(|e| e.error)?;
        }
        None => {
            temp.persist_noclobber(path).map_err(|e| e.error)?;
        }
    }
    #[cfg(windows)]
    if let Err(error) = temp.publish() {
        if expected.is_none() && error.kind() == std::io::ErrorKind::AlreadyExists {
            bail!("file appeared during approval/preparation; read it first");
        }
        return Err(error).with_context(|| path.display().to_string());
    }
    Ok(())
}

#[cfg(all(test, windows))]
mod windows_tests;
