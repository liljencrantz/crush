use crate::lang::command::OutputType::Known;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::signature::binary_input::BinaryInput;
use crate::lang::signature::binary_input::ToReader;
use crate::lang::signature::files;
use crate::lang::signature::files::Files;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::ScopeLoader;
use crate::lang::value::{Value, ValueType};
use signature::signature;

#[signature(
    io.bin.from,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::BinaryInputStream),
    short = "Read data (or input) as a binary stream.",
    long = "If no file is specified, the input must be either binary or a string which will be converted to a binary using utf-8, its raw bytes (`\\yXX`) as the bytes they stand for."
)]
struct From {
    #[unnamed()]
    #[description("what to read: a string is the path of a file to read, a glob or regex reads every file it matches, a binary is the data itself, and a binary_stream is read to its end. If unspecified, reads the input pipe, where a string is the data itself.")]
    files: Vec<BinaryInput>,
}

pub fn from(mut context: CommandContext) -> CrushResult<()> {
    let cfg: From = From::parse(context.remove_arguments(), &context.global_state.printer())?;
    let command_handle = context.command_handle().clone();
    context.output.send(Value::BinaryInputStream(
        cfg.files.to_reader(context.input, &command_handle)?,
    ))
}

#[signature(
    io.bin.to,
    can_block = true,
    needs_scope = false,
    dynamic_output = files::writer_dynamic_output,
    short = "Write specified iterator of strings to a file (or convert to BinaryStream) separated by newlines."
)]
struct To {
    #[unnamed()]
    #[description("destination file to write to. If unspecified, output is returned as a `binary_stream`.")]
    file: Option<Files>,
}

pub fn to(mut context: CommandContext) -> CrushResult<()> {
    let cfg: To = To::parse(context.remove_arguments(), &context.global_state.printer())?;
    let command_handle = context.command_handle().clone();

    match context.input.recv()? {
        Value::BinaryInputStream(mut input) => {
            let mut out = files::writer(cfg.file, context.output, &command_handle)?;
            std::io::copy(input.as_mut(), out.as_mut())?;
            Ok(())
        }
        Value::Binary(input) => {
            let mut out = files::writer(cfg.file, context.output, &command_handle)?;
            out.write(&input)?;
            Ok(())
        }
        v => command_error(format!(
            "Expected input to be a `binary_stream`, got a value of type `{}`.",
            v.value_type().brief()
        )),
    }
}

static BIN_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "from" => Entry::Value(|| Ok(Value::Command(From::create_command()))),
    "to" => Entry::Value(|| Ok(Value::Command(To::create_command()))),
};

pub fn declare(root: &mut ScopeLoader) -> CrushResult<()> {
    root.create_lazy_namespace(
        "bin",
        "Binary data I/O.",
        Some(
            "Reads and writes raw binary data unchanged -- the simplest of the `io` codecs, \
             with no structure or transformation applied. Useful as a building block, or for \
             commands that just need a `binary_stream` from a file or the pipeline."
                .into(),
        ),
        &BIN_COMMANDS,
    )?;
    Ok(())
}

