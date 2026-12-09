use crate::types::{HarnessError, Result};
use std::{fs::File, path::Path};

pub(super) fn validate_path(path: &Path) -> Result<()> {
    code_config::windows_path::validate(path)
        .map_err(|error| HarnessError::PathViolation(error.to_string()))
}

pub(super) fn open_root(path: &Path) -> Result<File> {
    code_config::windows_path::pin_directories(path)?
        .pop()
        .ok_or_else(|| HarnessError::PathViolation("missing session root directory handle".into()))
}

pub(super) fn open_readonly(root: &File, parts: &[String]) -> Result<File> {
    code_config::windows_path::open_beneath(root, parts)
        .map_err(|error| HarnessError::PathViolation(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn client_path_resolution_rejects_remote_names_before_authorization() {
        let root = tempfile::tempdir().unwrap();
        for raw in [r"\\server\share\file", r"\\?\UNC\server\share\file"] {
            assert!(matches!(
                super::super::resolve_contained_sync(root.path(), raw),
                Err(HarnessError::PathViolation(_))
            ));
        }
    }
    #[test]
    fn opens_regular_files_relative_to_root_and_rejects_streams_and_directories() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("nested")).unwrap();
        fs::write(tmp.path().join("nested").join("note.txt"), "ok").unwrap();
        let root = open_root(tmp.path()).unwrap();
        let file = open_readonly(&root, &["nested".into(), "note.txt".into()]).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 2);
        assert!(open_readonly(&root, &["nested".into()]).is_err());
        assert!(open_readonly(&root, &["nested".into(), "note.txt:other".into()]).is_err());
        assert!(open_readonly(&root, &["..".into(), "note.txt".into()]).is_err());
    }
}
