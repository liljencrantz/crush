use crate::lang::command::OutputType::Known;
use crate::builtins::external_error::ToCrushError;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::signature::binary_input::{BinaryInput, PathHint};
use crate::lang::signature::binary_input::ToReader;
use crate::lang::signature::files;
use crate::lang::signature::files::Files;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::ScopeLoader;
use crate::lang::{value::Value, value::ValueType};
use signature::signature;
use std::io::{BufReader, Read, Write};

#[signature(
    io.hex.from,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::BinaryInputStream),
    short = "Read a hexadecimal value and decode it.",
    long = "If no file is specified, use the input, which must be a binary or a string.",
    example = "\"68656c6c6f2c20776f726c6421\" | $hex.from",
)]
struct FromSignature {
    #[unnamed()]
    #[description("the data to read: a string or binary is the data itself, a binary_stream is read to its end, and a glob or regex reads the files it matches (use `$path.read` for one named file). If unspecified, reads from the input pipe.")]
    files: Vec<BinaryInput>,
}

pub fn from(mut context: CommandContext) -> CrushResult<()> {
    let cfg = FromSignature::parse(context.remove_arguments(), &context.global_state.printer())?;
    // A string argument is the data itself: if parsing it fails and it names a file,
    // the error says how to read that file instead.
    let hint = PathHint::new("$hex.from", &cfg.files);
    hint.apply(from_parsed(context, cfg))
}

fn from_parsed(context: CommandContext, cfg: FromSignature) -> CrushResult<()> {
    let command_handle = context.command_handle().clone();
    let mut reader = BufReader::new(cfg.files.to_reader(context.input, &command_handle)?);
    let (pipe_reader, mut writer) = os_pipe::pipe()?;
    context.output.send(Value::BinaryInputStream(Box::new(
        crate::builtins::pipe_binary_reader::PipeBinaryReader::from(pipe_reader),
    )))?;
    let mut bufin = [0; 4096];
    let mut bufout = [0; 2048];
    loop {
        let read = reader.read(&mut bufin)?;
        if read == 0 {
            break;
        }
        hex::decode_to_slice(&bufin[0..read], &mut bufout[0..read / 2]).to_crush("FromHexError")?;
        // A reader that has gone away (nothing downstream reads the result) is
        // the normal signal to stop, not a failure -- the same as every other
        // binary writer (see `ChannelWriter::write`). `write_all`, since a pipe
        // write may be partial.
        match writer.write_all(&bufout[0..read / 2]) {
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
            r => r?,
        }
    }
    Ok(())
}

#[signature(
    io.hex.to,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::BinaryInputStream),
    short = "Write specified binary or string as hexadecimal.",
    long = "If no file is specified, produce a binary stream as output.",
    example = "\"hello, world!\" | $hex.to",
)]
struct To {
    #[unnamed()]
    #[description("destination file to write to. If unspecified, output is returned as a `binary_stream`.")]
    file: Option<Files>,
}

pub fn to(mut context: CommandContext) -> CrushResult<()> {
    let cfg = To::parse(context.remove_arguments(), &context.global_state.printer())?;
    let command_handle = context.command_handle().clone();
    let mut out = files::writer(cfg.file, context.output, &command_handle)?;
    match context.input.recv()? {
        v @ (Value::String(_) | Value::Binary(_)) => {
            // A string's raw bytes (see `\y` in the language reference) are encoded
            // as the bytes they stand for.
            let input: std::borrow::Cow<[u8]> = match &v {
                Value::String(s) => pua_escape::encode(s),
                Value::Binary(b) => std::borrow::Cow::Borrowed(b),
                _ => unreachable!(),
            };
            let input: &[u8] = &input;
            let mut buf = vec![0; input.len() * 2];
            hex::encode_to_slice(input, &mut buf).to_crush("FromHexError")?;
            out.write(&buf)?;
        }
        Value::BinaryInputStream(mut stream) => {
            let mut buf = [0; 2048];
            let mut buf2 = [0; 4096];
            loop {
                let read = stream.read(&mut buf)?;
                if read == 0 {
                    break;
                }
                hex::encode_to_slice(&buf[0..read], &mut buf2[0..read * 2]).to_crush("FromHexError")?;
                out.write(&buf2[0..read * 2])?;
            }
        }
        v => {
            return command_error(format!(
                "Expected a binary stream or a string, encountered `{}`",
                v.value_type().brief().to_string()
            ));
        }
    }
    Ok(())
}

static HEX_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "from" => Entry::Value(|| Ok(Value::Command(FromSignature::create_command()))),
    "to" => Entry::Value(|| Ok(Value::Command(To::create_command()))),
};

pub fn declare(root: &mut ScopeLoader) -> CrushResult<()> {
    root.create_lazy_namespace(
        "hex",
        "Hexadecimal conversions.",
        Some(
            "Hexadecimal (base16) text encoding of binary data, using lowercase digits. Handy \
             for viewing or embedding binary data as plain, copy-pasteable text."
                .into(),
        ),
        &HEX_COMMANDS,
    )?;
    Ok(())
}
