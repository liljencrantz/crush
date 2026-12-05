use crate::lang::command::OutputType::Known;
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::signature::files::{Files, into_paths, resolve_files};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use chrono::{DateTime, Local};
use nix::libc::{S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFREG, S_IFSOCK};
use signature::signature;
use std::path::PathBuf;
use std::sync::Arc;

mod chmod;
mod chown;
mod files;
mod mkdir;
mod mounts;
mod rm;
mod touch;
mod usage;
mod walk;
mod watch;

/// Resolves `directory` the same way `files`/`usage` both do: if any file/pattern
/// argument was actually given (directly or piped in), resolve it to real paths --
/// otherwise default to the current working directory alone, rather than erroring or
/// producing no paths at all.
pub(super) fn resolve_files_or_cwd(
    context: &CommandContext,
    directory: Vec<Files>,
) -> CrushResult<Vec<PathBuf>> {
    let resolved = resolve_files(context, directory)?;
    if !resolved.is_empty() {
        into_paths(resolved)
    } else {
        Ok(vec![PathBuf::from(".")])
    }
}

#[signature(
    fs.cd,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Change to the specified working directory.",
)]
struct Cd {
    #[description("the new working directory.")]
    #[directories_only]
    destination: Files,
}

fn cd(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Cd::parse(context.remove_arguments(), &context.global_state.printer())?;

    let dir: Vec<PathBuf> = cfg.destination.try_into()?;
    match dir.len() {
        0 => return command_error("No new working directory specified."),
        1 => std::env::set_current_dir(&dir[0])?,
        n => {
            return command_error(format!(
                "Single new working directory expected, found {} different paths.",
                n
            ));
        }
    }
    context.output.send(Value::Empty)
}

static STAT_OUTPUT_TYPE: [ColumnType; 18] = [
    ColumnType::new("is_socket", ValueType::Bool, "true if the file is a Unix domain socket."),
    ColumnType::new("is_symlink", ValueType::Bool, "true if the file is a symbolic link."),
    ColumnType::new("is_file", ValueType::Bool, "true if the file is a regular file."),
    ColumnType::new("is_block", ValueType::Bool, "true if the file is a block device."),
    ColumnType::new("is_dir", ValueType::Bool, "true if the file is a directory."),
    ColumnType::new("is_char", ValueType::Bool, "true if the file is a character device."),
    ColumnType::new("is_fifo", ValueType::Bool, "true if the file is a named pipe (FIFO)."),
    ColumnType::new("inode", ValueType::Integer, "the file's inode number."),
    ColumnType::new("nlink", ValueType::Integer, "the number of hard links to the file."),
    ColumnType::new("uid", ValueType::Integer, "the id of the file's owning user."),
    ColumnType::new("gid", ValueType::Integer, "the id of the file's owning group."),
    ColumnType::new("size", ValueType::Integer, "the file's size in bytes."),
    ColumnType::new("block_size", ValueType::Integer, "the size of the filesystem blocks the file is stored in."),
    ColumnType::new("blocks", ValueType::Integer, "the number of blocks allocated to the file."),
    ColumnType::new("access_time", ValueType::Time, "when the file was last accessed."),
    ColumnType::new("modification_time", ValueType::Time, "when the file's contents were last modified."),
    ColumnType::new("creation_time", ValueType::Time, "when the file was created."),
    ColumnType::new("file", ValueType::File, "the file this row describes."),
];

#[signature(
    fs.stat,
    can_block = true,
    output = Known(ValueType::table_input_stream(&STAT_OUTPUT_TYPE)),
    short = "Return a row with information about each file.",
    long = "The return value contains the following columns:",
    long = "* `is_socket` (`bool`) is the file is a socket.",
    long = "* `is_symlink` (`bool`) is the file a symbolic link.",
    long = "* `is_block` (`bool`) is the file a block device.",
    long = "* `is_dir` (`bool`) is the file is a directory.",
    long = "* `is_char` (`bool`) is the file a character_device.",
    long = "* `is_fifo` (`bool`) is the file a fifo.",
    long = "* `inode` (`integer`) the inode number of the file.",
    long = "* `nlink` (`integer`) the number of hardlinks to the file.",
    long = "* `uid` (`integer`) The user id of the file owner.",
    long = "* `gid` (`integer`) The group id of the file owner.",
    long = "* `size` (`integer`) File size in bytes.",
    long = "* `block_size` (`integer`) The size of a single block on the device storing this file.",
    long = "* `blocks` (`integer`) The number of blocks used to store this file.",
    long = "* `access_time` (`time`) The last time this file was accessed.",
    long = "* `modification_time` (`time`) The last time this file was modified.",
    long = "* `creation_time` (`time`) The time this file was created.",
    long = "* `file` (`path`) The filename.",
)]
struct Stat {
    #[unnamed()]
    #[description("the files to show the status for.")]
    destination: Vec<Files>,
    #[description("stat symlinks, not the files they point to.")]
    #[default(false)]
    symlink: bool,
}

fn stat(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Stat = Stat::parse(context.remove_arguments(), &context.global_state.printer())?;
    let output = context.initialize_output(&STAT_OUTPUT_TYPE)?;

    let destination = crate::lang::signature::files::resolve_files(&context, cfg.destination)?;
    let v = crate::lang::signature::files::into_paths(destination)?;

    for file in v {
        let metadata = if cfg.symlink {
            nix::sys::stat::lstat(&file)
        } else {
            nix::sys::stat::stat(&file)
        }?;

        output.send(Row::new(vec![
            Value::Bool((metadata.st_mode & S_IFSOCK) == S_IFSOCK),
            Value::Bool((metadata.st_mode & S_IFLNK) == S_IFLNK),
            Value::Bool((metadata.st_mode & S_IFREG) == S_IFREG),
            Value::Bool((metadata.st_mode & S_IFBLK) == S_IFBLK),
            Value::Bool((metadata.st_mode & S_IFDIR) == S_IFDIR),
            Value::Bool((metadata.st_mode & S_IFCHR) == S_IFCHR),
            Value::Bool((metadata.st_mode & S_IFIFO) == S_IFIFO),
            Value::Integer(metadata.st_ino as i128),
            Value::Integer(metadata.st_nlink as i128),
            Value::Integer(metadata.st_uid as i128),
            Value::Integer(metadata.st_gid as i128),
            Value::Integer(metadata.st_size as i128),
            Value::Integer(metadata.st_blksize as i128),
            Value::Integer(metadata.st_blocks as i128),
            Value::Time(
                DateTime::from_timestamp(metadata.st_atime, 0)
                    .ok_or("Failed to parse timestamp")?
                    .with_timezone(&Local),
            ),
            Value::Time(
                DateTime::from_timestamp(metadata.st_mtime, 0)
                    .ok_or("Failed to parse timestamp")?
                    .with_timezone(&Local),
            ),
            Value::Time(
                DateTime::from_timestamp(metadata.st_ctime, 0)
                    .ok_or("Failed to parse timestamp")?
                    .with_timezone(&Local),
            ),
            Value::File(Arc::from(file.as_path())),
        ]))?;
    }
    context.output.send(Value::Empty)
}

#[signature(
    fs.pwd,
    can_block = false,
    output = Known(ValueType::File),
    short = "Return the current working directory.",
)]
struct Pwd {}

fn pwd(context: CommandContext) -> CrushResult<()> {
    context.output.send(Value::from(crate::util::file::cwd()?))
}

// A plain name->constructor table, not a loader closure: looking up e.g. just
// `$fs.cd` only ever calls Cd::create_command, never touching the other six
// commands' constructors. The string on the left of each `=>` has to be the same
// literal already given to that command's own `#[signature(fs.xxx, ...)]` --
// phf_map! computes its hash layout at macro-expansion time, before type checking,
// so it can only ever see a literal here, never a path like `Cd::NAME`.
static FS_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "files" => Entry::Value(|| Ok(Value::Command(files::FilesSignature::create_command()))),
    "cd" => Entry::Value(|| Ok(Value::Command(Cd::create_command()))),
    "chmod" => Entry::Value(|| Ok(Value::Command(chmod::Chmod::create_command()))),
    "chown" => Entry::Value(|| Ok(Value::Command(chown::Chown::create_command()))),
    "mkdir" => Entry::Value(|| Ok(Value::Command(mkdir::MkDir::create_command()))),
    "mounts" => Entry::Value(|| Ok(Value::Command(mounts::Mounts::create_command()))),
    "rm" => Entry::Value(|| Ok(Value::Command(rm::Rm::create_command()))),
    "touch" => Entry::Value(|| Ok(Value::Command(touch::Touch::create_command()))),
    "pwd" => Entry::Value(|| Ok(Value::Command(Pwd::create_command()))),
    "stat" => Entry::Value(|| Ok(Value::Command(Stat::create_command()))),
    "usage" => Entry::Value(|| Ok(Value::Command(usage::Usage::create_command()))),
    "watch" => Entry::Value(|| Ok(Value::Command(watch::Watch::create_command()))),
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    let e = root.create_lazy_namespace(
        "fs",
        "File system functionality.",
        Some(
            "Commands for working with the filesystem: listing and stat-ing files (`files`, \
             `stat`), changing directory (`cd`), computing disk usage (`usage`), listing \
             mount points (`mounts`), and watching a path for changes (`watch`). Imported \
             into the global scope, so e.g. `$fs.cd` and bare `cd` are the same command."
                .into(),
        ),
        &FS_COMMANDS,
    )?;
    root.r#use(&e);
    Ok(())
}
