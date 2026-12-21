use crate::lang::any_str::AnyStr;
use crate::data::binary::BinaryReader;
use crate::lang::command::Command;
use crate::lang::command::OutputType::Known;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::signature::text::Text;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::this::This;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use ordered_map::OrderedMap;
use signature::signature;
use std::fs::File;
use std::sync::OnceLock;

pub fn methods() -> &'static OrderedMap<AnyStr, Command> {
    static CELL: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut res: OrderedMap<AnyStr, Command> = OrderedMap::new();
        Exists::declare_method(&mut res);
        GetItem::declare_method(&mut res);
        Write::declare_method(&mut res);
        Read::declare_method(&mut res);
        Parent::declare_method(&mut res);
        Name::declare_method(&mut res);
        res
    })
}

#[signature(
    types.file.exists,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if the file exists.",
)]
struct Exists {}

pub fn exists(mut context: CommandContext) -> CrushResult<()> {
    context
        .output
        .send(Value::Bool(context.this.file()?.exists()))
}

#[signature(
    types.file.__getitem__,
    can_block = false,
    output = Known(ValueType::File),
    short = "Return a file or subdirectory in the specified base directory.",
    example = "$filename := foo.txt",
    example = "$base_directory := .",
    example = "$file := $base_directory[$filename]",
)]
struct GetItem {
    #[description("the name of the file or subdirectory.")]
    #[file_completion]
    name: Text,
}

pub fn __getitem__(mut context: CommandContext) -> CrushResult<()> {
    let base_directory = context.this.file()?;
    let cfg = GetItem::parse(context.remove_arguments(), &context.global_state.printer())?;
    context
        .output
        .send(Value::from(base_directory.join(&cfg.name.as_path())))
}

#[signature(
    types.file.write,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::Empty),
    short = "Write a binary_stream to this file. If no stream is given, input pipe must be one.",
)]
struct Write {}

fn write(mut context: CommandContext) -> CrushResult<()> {
    let _cfg = Write::parse(context.remove_arguments(), &context.global_state.printer())?;
    match context.input.recv()? {
        Value::BinaryInputStream(mut input) => {
            let mut out = File::create(context.this.file()?)?;
            std::io::copy(input.as_mut(), &mut out)?;
            Ok(())
        }
        _ => command_error("Expected a binary stream."),
    }
}

#[signature(
    types.file.read,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::BinaryInputStream),
    short = "A read source for binary_stream values.",
)]
struct Read {}

fn read(mut context: CommandContext) -> CrushResult<()> {
    context
        .output
        .send(Value::BinaryInputStream(<dyn BinaryReader>::paths(vec![
            context.this.file()?,
        ])?))
}

#[signature(
    types.file.name,
    can_block = false,
    output = Known(ValueType::String),
    short = "The name (excluding path) of this file, as a string.",
)]
struct Name {}

fn name(mut context: CommandContext) -> CrushResult<()> {
    context.output.send(Value::from(
        context
            .this
            .file()?
            .file_name()
            .map(pua_escape::from_os_str)
            .ok_or("Invalid file path.")?
            .into_owned(),
    ))
}

#[signature(
    types.file.parent,
    can_block = false,
    output = Known(ValueType::File),
    short = "The parent directory of this file.",
)]
struct Parent {}

fn parent(mut context: CommandContext) -> CrushResult<()> {
    context.output.send(Value::from(
        context.this.file()?.parent().ok_or("Invalid file path.")?,
    ))
}

