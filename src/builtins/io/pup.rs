use crate::lang::command::OutputType::Unknown;
use crate::lang::errors::CrushResult;
use crate::lang::serialization::model::format_header::Compression;
use crate::lang::serialization::{
    PUP_FILE_FORMAT_VERSION, deserialize_reader, read_file_preamble, read_format_header,
    serialize_writer, wrap_compressed_reader, wrap_compressed_writer, write_file_preamble,
    write_format_header,
};
use crate::lang::signature::binary_input::{BinaryInput, PathHint};
use crate::lang::signature::binary_input::ToReader;
use crate::lang::signature::files;
use crate::lang::signature::files::Files;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::ScopeLoader;
use crate::lang::value::Value;
use signature::signature;
use std::io::{Read, Write};

#[signature(
    io.pup.to,
    can_block = true,
    needs_scope = false,
    output = Unknown,
    dynamic_output = files::writer_dynamic_output,
    short = "Serialize to pup format.",
    long = "Pup is the native crush serialization format. All Crush types, including",
    long = "lambdas can be serialized to this format.",
    long = "Every pup file/stream this writes starts with a version preamble and a",
    long = "format header, and its body is zstd-compressed by default -- both transparent",
    long = "to `$pup.from`. Compression means more of the output is buffered internally",
    long = "before any of it reaches the destination; a destination meant to be tailed",
    long = "live by a separate process (rather than read back whole, later, by `$pup.from`",
    long = "itself) shouldn't rely on `$pup.to` delivering bytes promptly.",
    example = "files | $pup.to")]
struct To {
    #[unnamed()]
    #[description("destination file to write to. If unspecified, output is returned as a `binary_stream`.")]
    file: Option<Files>,
}

fn to(mut context: CommandContext) -> CrushResult<()> {
    let cfg: To = To::parse(context.remove_arguments(), &context.global_state.printer())?;
    let command_handle = context.command_handle().clone();
    let mut dest: Box<dyn Write + Send> = files::writer(cfg.file, context.output, &command_handle)?;
    let compression = Compression::Zstd;
    write_file_preamble(&mut dest, PUP_FILE_FORMAT_VERSION)?;
    write_format_header(&mut dest, compression)?;
    let (dest, finisher) = wrap_compressed_writer(dest, compression)?;
    let value = context.input.recv()?;
    serialize_writer(value, dest)?.join()?;
    // Explicit, not left to a `Drop`: this is where the compressed stream's
    // buffered bytes (for a typical value, all of them) and trailer actually
    // reach the destination, so a write failure here (a full disk, a closed
    // downstream `binary_stream`) has to fail `to` itself -- see
    // `wrap_compressed_writer`'s own doc comment.
    finisher.finish()
}

#[signature(
    io.pup.from,
    can_block = true,
    output = Unknown,
    short = "Parse pup format.",
    long = "Reads back a pup file/stream written by `$pup.to`: its version preamble and",
    long = "format header (including whatever compression it names) are read and undone",
    long = "transparently before the value itself is decoded.",
    example = "$path.read ./serialized.pup | $pup.from")]
struct From {
    #[unnamed()]
    #[description("the data to read: a string or binary is the data itself, a binary_stream is read to its end, and a glob or regex reads the files it matches (use `$path.read` for one named file). If unspecified, reads from the input pipe.")]
    files: Vec<BinaryInput>,
}

fn from(mut context: CommandContext) -> CrushResult<()> {
    let cfg = From::parse(context.remove_arguments(), &context.global_state.printer())?;
    // A string argument is the data itself: if parsing it fails and it names a file,
    // the error says how to read that file instead.
    let hint = PathHint::new("$pup.from", &cfg.files);
    hint.apply(from_parsed(context, cfg))
}

fn from_parsed(context: CommandContext, cfg: From) -> CrushResult<()> {
    let command_handle = context.command_handle().clone();
    let mut src: Box<dyn Read + Send> = cfg.files.to_reader(context.input, &command_handle)?;
    read_file_preamble(&mut src)?;
    let compression = read_format_header(&mut src)?;
    let src = wrap_compressed_reader(src, compression)?;
    context.output.send(deserialize_reader(src, &context.scope)?)
}

static PUP_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "from" => Entry::Value(|| Ok(Value::Command(From::create_command()))),
    "to" => Entry::Value(|| Ok(Value::Command(To::create_command()))),
};

pub fn declare(root: &mut ScopeLoader) -> CrushResult<()> {
    root.create_lazy_namespace(
        "pup",
        "Pup I/O.",
        Some(
            "Crush's own native binary serialization format, able to represent every Crush \
             value exactly, including types the other `io` formats can't (like \
             `table_input_stream`). Used internally to pass values between Crush processes, \
             e.g. when `sudo` or `$remote.exec` runs a closure in another process."
                .into(),
        ),
        &PUP_COMMANDS,
    )?;
    Ok(())
}
