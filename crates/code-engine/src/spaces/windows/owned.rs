//! Unix owner/sticky-bit rules do not establish who can replace a Windows
//! directory component. Do not grant temporary-directory write exemptions.
use std::path::Path;

pub(super) fn anchored(_: &Path) -> bool {
    false
}

pub(super) fn can_write(_: &Path, _: &Path) -> bool {
    false
}
