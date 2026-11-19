use super::walk::walk;
use crate::lang::command::OutputType::Known;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::signature::files::{Files, resolve_files};
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use crate::util::directory_lister::directory_lister;
use nix::fcntl::AT_FDCWD;
use nix::sys::stat::{FchmodatFlags, Mode, fchmodat, lstat};
use signature::signature;
use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

const OWNER: u32 = 6;
const GROUP: u32 = 3;
const OTHER: u32 = 0;

enum PermissionAdjustment {
    Add,
    Remove,
    Set,
}

const READ: u32 = 4;
const WRITE: u32 = 2;
const EXECUTE: u32 = 1;

fn apply_permission(perm: &str, mut current: u32) -> CrushResult<u32> {
    let mut class_done = false;
    let mut classes = HashSet::new();
    let mut adjustments = PermissionAdjustment::Add;
    let mut modes = 0u32;

    for c in perm.chars() {
        match class_done {
            false => match c {
                'u' => {
                    classes.insert(OWNER);
                }
                'g' => {
                    classes.insert(GROUP);
                }
                'o' => {
                    classes.insert(OTHER);
                }
                'a' => {
                    classes.insert(OWNER);
                    classes.insert(GROUP);
                    classes.insert(OTHER);
                }
                '+' => {
                    class_done = true;
                }
                '-' => {
                    adjustments = PermissionAdjustment::Remove;
                    class_done = true;
                }
                '=' => {
                    adjustments = PermissionAdjustment::Set;
                    class_done = true;
                }
                c => {
                    return command_error(format!(
                        "Illegal character in class-part of permission: {}",
                        c
                    ));
                }
            },
            true => match c {
                'r' => modes |= READ,
                'w' => modes |= WRITE,
                'x' => modes |= EXECUTE,
                c => {
                    return command_error(format!(
                        "Illegal character in mode-part of permission: {}.",
                        c
                    ));
                }
            },
        }
    }

    if !class_done {
        return command_error("Premature end of permission.");
    }

    if classes.is_empty() {
        return command_error("No user classes specified in permission.");
    }

    for cl in classes {
        match adjustments {
            PermissionAdjustment::Add => {
                current |= modes << cl;
            }
            PermissionAdjustment::Remove => {
                current = current & !(modes << cl);
            }
            PermissionAdjustment::Set => {
                current = current & !(7 << cl);
                current |= modes << cl;
            }
        }
    }

    Ok(current)
}

#[signature(
    fs.chmod,
    can_block = true,
    output = Known(ValueType::Empty),
    short = "Change permissions of one or more files.",
    long = "Permissions are strings of the form [classes...][adjustment][modes..].",
    long = "* A class is one of u, g, o, a, signifying file owner, file group, other users and all users, respectively.",
    long = "* The adjustment must be one of +, -, and =, signifying added permissions, removed permissions and set permissions, respectively.",
    long = "* A mode is one of r w, x, signifying read, write and execute permissions.",
    example = "chmod foo.txt permissions=\"a=\" permissions=\"u+r\" # First strip all rights for all users, then re-add read rights for the owner",
    example = "files --recursive | select file | chmod permissions=\"a+r\" # Make everything in the current directory world-readable",
)]
pub struct Chmod {
    #[unnamed()]
    #[description("the files to change the permissions of.")]
    files: Vec<Files>,
    #[description("the set of permission adjustments to apply, in order.")]
    permissions: Vec<String>,
    #[description("if a target is a symlink, affect what it points to instead of the symlink itself.")]
    #[default(true)]
    follow_symlinks: bool,
    #[description("if a target is a directory, recursively change permissions of its contents as well.")]
    #[default(false)]
    recursive: bool,
}

fn apply_to_one_file(path: &Path, permissions: &[String], follow_symlinks: bool) -> CrushResult<()> {
    let mut current: u32 = if follow_symlinks {
        std::fs::metadata(path)?.permissions().mode()
    } else {
        lstat(path)?.st_mode as u32
    };

    for perm in permissions {
        current = apply_permission(perm, current)?;
    }

    let flag = if follow_symlinks {
        FchmodatFlags::FollowSymlink
    } else {
        FchmodatFlags::NoFollowSymlink
    };
    fchmodat(
        AT_FDCWD,
        path,
        Mode::from_bits_truncate(current as nix::libc::mode_t),
        flag,
    )?;
    Ok(())
}

fn chmod(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Chmod::parse(context.remove_arguments(), &context.global_state.printer())?;
    let files = resolve_files(&context, cfg.files)?;
    let paths = crate::lang::signature::files::into_paths(files)?;

    let lister = directory_lister();
    for path in paths {
        let is_directory = if cfg.follow_symlinks {
            path.is_dir()
        } else {
            std::fs::symlink_metadata(&path)
                .map(|m| m.is_dir())
                .unwrap_or(false)
        };
        walk(&path, is_directory, cfg.recursive, &lister, &mut |p| {
            apply_to_one_file(p, &cfg.permissions, cfg.follow_symlinks)
        })?;
    }

    context.output.send(Value::Empty)
}
