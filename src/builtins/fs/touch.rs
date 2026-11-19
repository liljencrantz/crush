use super::walk::walk;
use crate::lang::command::OutputType::Known;
use crate::lang::errors::{CrushResult, error};
use crate::lang::signature::files::{Files, into_paths, resolve_files};
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use crate::util::directory_lister::directory_lister;
use nix::errno::Errno;
use nix::fcntl::AT_FDCWD;
use nix::sys::stat::{UtimensatFlags, utimensat};
use nix::sys::time::TimeSpec;
use signature::signature;
use std::fs::File;
use std::path::Path;

#[signature(
    fs.touch,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Set the modification and access times of one or more files.",
    long = "If a file doesn't exist, it is created.",
    example = "touch foo.txt",
    example = "files --recursive | select file | touch",
)]
pub struct Touch {
    #[unnamed()]
    #[description("the files to touch.")]
    files: Vec<Files>,
    #[description("do not create a file if it doesn't exist.")]
    #[default(false)]
    no_create: bool,
    #[description("if a target is a symlink, affect what it points to instead of the symlink itself.")]
    #[default(true)]
    follow_symlinks: bool,
    #[description("if a target is a directory, recursively touch its contents as well.")]
    #[default(false)]
    recursive: bool,
}

fn apply_to_one_file(path: &Path, no_create: bool, follow_symlinks: bool) -> CrushResult<()> {
    let flag = if follow_symlinks {
        UtimensatFlags::FollowSymlink
    } else {
        UtimensatFlags::NoFollowSymlink
    };
    match utimensat(
        AT_FDCWD,
        path,
        &TimeSpec::UTIME_NOW,
        &TimeSpec::UTIME_NOW,
        flag,
    ) {
        Ok(_) => Ok(()),
        Err(Errno::ENOENT) => {
            if !no_create {
                File::create_new(path)?;
            }
            Ok(())
        }
        Err(err) => error(err.to_string()),
    }
}

fn touch(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Touch::parse(context.remove_arguments(), &context.global_state.printer())?;
    let files = resolve_files(&context, cfg.files)?;
    let paths = into_paths(files)?;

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
            apply_to_one_file(p, cfg.no_create, cfg.follow_symlinks)
        })?;
    }

    context.output.send(Value::Empty)
}
