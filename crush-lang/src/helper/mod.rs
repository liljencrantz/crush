//! Helpers: an optional second executable, named by a native command's `.signature`
//! and living in the same directory, that crush may consult for dynamic output types
//! and custom tab completion. This module holds the discovery-time pieces; see
//! `docs/superpowers/specs/2026-12-15-native-command-helpers-design.md`.

use crate::lang::command::native_exec::{
    has_safe_permission_bits, is_root_owned_and_not_group_world_writable,
};
use crate::lang::errors::{CrushResult, error};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// A validated helper binary and what the signature declared it is for.
#[derive(Clone, Debug)]
pub struct HelperSpec {
    /// Canonicalized path of the helper executable.
    pub path: PathBuf,
    pub dynamic_output: bool,
    pub custom_completion: bool,
}

/// Checks that `helper` is safe to ever execute and returns its canonical path. It must
/// be a regular, executable file with neither setuid nor setgid bits and not group/world
/// writable; and if the command's own `.exec` is setuid, the helper must additionally be
/// root-owned, since it's trusted to describe a privileged command and so must be as
/// hard to replace as that command. The helper itself always runs as the user, never
/// with the command's privileges.
pub fn check_helper_file(helper: &Path, exec_is_setuid: bool) -> CrushResult<PathBuf> {
    let canonical = std::fs::canonicalize(helper)?;
    let meta = std::fs::metadata(&canonical)?;
    let mode = meta.mode();
    if !meta.is_file() {
        return error(format!("helper `{}` is not a regular file", canonical.display()));
    }
    if mode & 0o111 == 0 {
        return error(format!("helper `{}` is not executable", canonical.display()));
    }
    if mode & 0o6000 != 0 {
        return error(format!(
            "helper `{}` has the setuid or setgid bit set",
            canonical.display()
        ));
    }
    if !has_safe_permission_bits(mode) {
        return error(format!(
            "helper `{}` is group or world writable",
            canonical.display()
        ));
    }
    if exec_is_setuid && !is_root_owned_and_not_group_world_writable(&meta) {
        return error(format!(
            "helper `{}` must be root-owned, since the command's `.exec` file is setuid",
            canonical.display()
        ));
    }
    Ok(canonical)
}
pub mod client;
pub mod protocol;
pub mod serve;
pub mod pool;
