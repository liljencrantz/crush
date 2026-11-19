use super::walk::walk;
use crate::lang::command::OutputType::Known;
use crate::lang::errors::CrushResult;
use crate::lang::signature::files::{Files, resolve_files};
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use crate::util::directory_lister::directory_lister;
use crate::util::user_map::{get_gid, get_uid};
use nix::fcntl::{AT_FDCWD, AtFlags};
use nix::unistd::fchownat;
use signature::signature;
use std::ops::Add;
use std::path::Path;

#[signature(
    fs.chown,
    can_block = true,
    output = Known(ValueType::Empty),
    short = "Change owner of one or more files.",
    example = "chown foo.txt user=\"root\" group=\"wheel\"",
    example = "files --recursive | select file | chown user=\"root\"",
)]
pub struct Chown {
    #[unnamed()]
    #[description("the files to change the owner of.")]
    files: Vec<Files>,
    #[description("the owning user for the files.")]
    user: Option<String>,
    #[description("the owning group for the files.")]
    group: Option<String>,
    #[description("if a target is a symlink, affect what it points to instead of the symlink itself.")]
    #[default(true)]
    follow_symlinks: bool,
    #[description("if a target is a directory, recursively change the owner of its contents as well.")]
    #[default(false)]
    recursive: bool,
}

fn apply_to_one_file(
    path: &Path,
    uid: &Option<sysinfo::Uid>,
    gid: &Option<sysinfo::Gid>,
    follow_symlinks: bool,
) -> CrushResult<()> {
    let flag = if follow_symlinks {
        AtFlags::empty()
    } else {
        AtFlags::AT_SYMLINK_NOFOLLOW
    };
    fchownat(
        AT_FDCWD,
        path,
        uid.clone().map(|i| i.add(0).into()),
        gid.clone().map(|i| i.add(0).into()),
        flag,
    )?;
    Ok(())
}

fn chown(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Chown::parse(context.remove_arguments(), &context.global_state.printer())?;

    let uid = if let Some(name) = &cfg.user {
        Some(get_uid(name)?.ok_or(format!("Unknown user {}", name))?)
    } else {
        None
    };

    let gid = if let Some(name) = &cfg.group {
        Some(get_gid(name)?.ok_or(format!("Unknown group {}", name))?)
    } else {
        None
    };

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
            apply_to_one_file(p, &uid, &gid, cfg.follow_symlinks)
        })?;
    }

    context.output.send(Value::Empty)
}
