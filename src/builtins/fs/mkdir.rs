use crate::lang::command::OutputType::Known;
use crate::lang::errors::{CrushResult, data_error};
use crate::lang::signature::files::{Files, into_paths, resolve_files};
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use signature::signature;
use std::fs::create_dir;
use std::path::Path;

#[signature(
    fs.mkdir,
    can_block = false,
    output = Known(ValueType::Empty),
    short = "Create one or more directories.",
    example = "mkdir foo",
    example = "mkdir bar baz qux",
)]
pub struct MkDir {
    #[unnamed()]
    #[description("the directories to create.")]
    files: Vec<Files>,
    #[description("do not throw an error if a directory already exists.")]
    #[default(false)]
    ignore_existing: bool,
}

fn mkdir_recursive(path: &Path, leaf: bool, ignore_existing: bool) -> CrushResult<()> {
    if path.exists() && path.is_dir() {
        if leaf && !ignore_existing {
            data_error(format!("Directory `{}` already exists.", path.display()))
        } else {
            Ok(())
        }
    } else {
        // A relative path with a single component (`foo`) has the empty path as its
        // parent, which is the current directory, not something to create.
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            mkdir_recursive(parent, false, ignore_existing)?;
        }
        Ok(create_dir(path)?)
    }
}

fn mkdir(mut context: CommandContext) -> CrushResult<()> {
    let cfg = MkDir::parse(context.remove_arguments(), &context.global_state.printer())?;
    let files = resolve_files(&context, cfg.files)?;
    let paths = into_paths(files)?;
    for path in paths {
        mkdir_recursive(&path, true, cfg.ignore_existing)?;
    }
    context.output.send(Value::Empty)
}
