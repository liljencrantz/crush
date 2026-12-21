//! `$path`: commands that work on a path. A path is a plain string; these commands are
//! what used to be the methods of the removed `file` type.

use crate::data::binary::BinaryReader;
use crate::lang::command::OutputType::Known;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::signature::text::Text;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::{Entry, Scope};
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use signature::signature;
use std::fs::File;
use std::path::PathBuf;

/// The path a `Text` names: a string's raw bytes (see the `pua-escape` crate) become the
/// path's bytes, so every path, valid UTF-8 or not, round-trips.
fn path_of(text: &Text) -> PathBuf {
    pua_escape::to_path_buf(&text.to_string_total())
}

#[signature(
    path.exists,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if a file (or directory, or anything else) exists at the path.",
    long = "A symbolic link is followed: a link to a file that doesn't exist doesn't exist either.",
    example = "$path.exists ./Cargo.toml",
    example = "$path.exists ~/.config/crush",
)]
struct Exists {
    #[description("the path.")]
    #[file_completion]
    path: Text,
}

fn exists(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Exists::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(Value::Bool(path_of(&cfg.path).exists()))
}

#[signature(
    path.join,
    can_block = false,
    output = Known(ValueType::String),
    short = "Join any number of path components into one path.",
    long = "Each part is appended to the path so far, with a `/` between them if the path so far doesn't already end with one. A part that is itself an absolute path (starts with `/`) replaces the whole path so far, so `$path.join /a /b` is `/b`. An empty part adds a trailing `/`. This is exactly what Rust's `Path::join` does, applied one part at a time.",
    long = "Nothing is looked up on disk: the parts needn't exist, and `..` and `.` are kept as they are.",
    example = "$path.join ./src builtins path.rs # ./src/builtins/path.rs",
    example = "$path.join ~ .config crush # e.g. /home/me/.config/crush",
    example = "$path.join /etc /tmp # /tmp: an absolute part starts over",
)]
struct Join {
    #[description("the first part of the path.")]
    #[file_completion]
    base: Text,
    #[unnamed()]
    #[description("the parts to append to it, in order.")]
    #[file_completion]
    parts: Vec<Text>,
}

fn join(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Join::parse(context.remove_arguments(), &context.global_state.printer())?;
    let mut res = path_of(&cfg.base);
    for part in &cfg.parts {
        res = res.join(path_of(part));
    }
    context.output.send(Value::from(res))
}

#[signature(
    path.read,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::BinaryInputStream),
    short = "Read the file at the path, as a `binary_stream`.",
    long = "The stream reads the file lazily, as it is consumed. Pipe it into a decoder such as `$json.from` or `$lines.from` to parse it, or through `materialize` to get a `binary` value.",
    example = "$path.read ./Cargo.toml | $toml.from",
    example = "$path.read ./notes.txt | $lines.from",
)]
struct Read {
    #[description("the file to read.")]
    #[file_completion]
    path: Text,
}

fn read(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Read::parse(context.remove_arguments(), &context.global_state.printer())?;
    context
        .output
        .send(Value::BinaryInputStream(<dyn BinaryReader>::paths(vec![
            path_of(&cfg.path),
        ])?))
}

#[signature(
    path.write,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::Empty),
    short = "Write the `binary_stream` piped into this command to the file at the path.",
    long = "The file is created if it doesn't exist, and replaced if it does.",
    example = "$path.read ./a.txt | $path.write ./b.txt",
    example = "\"hello\" | $bin.from | $path.write ./greeting.txt",
)]
struct Write {
    #[description("the file to write.")]
    #[file_completion]
    path: Text,
}

fn write(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Write::parse(context.remove_arguments(), &context.global_state.printer())?;
    match context.input.recv()? {
        Value::BinaryInputStream(mut input) => {
            let mut out = File::create(path_of(&cfg.path))?;
            std::io::copy(input.as_mut(), &mut out)?;
            context.output.empty()
        }
        _ => command_error("Expected a binary stream."),
    }
}

#[signature(
    path.name,
    can_block = false,
    output = Known(ValueType::String),
    short = "The last component of the path: the name of the file, without the directories leading to it.",
    long = "A path ending in `..`, or the root directory, has no name, which is an error.",
    example = "$path.name /usr/bin/env # env",
    example = "$path.name ./src/main.rs # main.rs",
)]
struct Name {
    #[description("the path.")]
    #[file_completion]
    path: Text,
}

fn name(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Name::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(Value::from(
        path_of(&cfg.path)
            .file_name()
            .map(pua_escape::from_os_str)
            .ok_or("Invalid file path.")?
            .into_owned(),
    ))
}

#[signature(
    path.parent,
    can_block = false,
    output = Known(ValueType::String),
    short = "The path without its last component: the directory the file is in.",
    long = "The path isn't looked up on disk, so the parent of a relative name like `foo.txt` is the empty string, not `.`. The root directory has no parent, which is an error.",
    example = "$path.parent /usr/bin/env # /usr/bin",
)]
struct Parent {
    #[description("the path.")]
    #[file_completion]
    path: Text,
}

fn parent(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Parent::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(Value::from(
        path_of(&cfg.path).parent().ok_or("Invalid file path.")?,
    ))
}

static PATH_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "exists" => Entry::Value(|| Ok(Value::Command(Exists::create_command()))),
    "join" => Entry::Value(|| Ok(Value::Command(Join::create_command()))),
    "name" => Entry::Value(|| Ok(Value::Command(Name::create_command()))),
    "parent" => Entry::Value(|| Ok(Value::Command(Parent::create_command()))),
    "read" => Entry::Value(|| Ok(Value::Command(Read::create_command()))),
    "write" => Entry::Value(|| Ok(Value::Command(Write::create_command()))),
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    root.create_lazy_namespace(
        "path",
        "Commands that work on a path.",
        Some(
            "A path is a plain string: `./foo`, `/etc` and `~/x` written bare are strings, \
             as are the file names `files` and globs produce. A file name that isn't valid \
             UTF-8 still round-trips exactly, its invalid bytes held as raw bytes (`\\yHH`, \
             see `help string`). These commands take the path as their first argument, \
             e.g. `$path.exists ./x`: `join` builds a path from parts, `name` and `parent` \
             take one apart, `exists` checks whether it exists, and `read` and `write` \
             read and write the file it names."
                .into(),
        ),
        &PATH_COMMANDS,
    )?;
    Ok(())
}
