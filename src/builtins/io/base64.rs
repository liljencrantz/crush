use crate::lang::command::OutputType::Known;
use crate::lang::errors::{CrushResult, command_error, data_error};
use crate::lang::signature::binary_input::{BinaryInput, PathHint};
use crate::lang::signature::binary_input::ToReader;
use crate::lang::signature::files;
use crate::lang::signature::files::Files;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::ScopeLoader;
use crate::lang::{value::Value, value::ValueType};
use base64::Engine;
use base64::engine::GeneralPurpose;
use signature::signature;
use std::io::{BufReader, Read, Write};

#[signature(
    io.base64.from,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::BinaryInputStream),
    short = "Read a Base64 value and decode it.",
    long = "If no file is specified, use the input, which must be a binary or a string.",
    long = "",
    long = "The standard alphabet follows RFC 4648, and uses `a`-`z`, `A`-`Z`, `0`-`9`, `+`, and `/`. The urlsafe alphabet uses `a-`z, `A`-`Z`, `0`-`9`, `-`, and `.`. Both use `=` for padding.",
    example = "# Will output hello, world!",
    example = "\"aGVsbG8sIHdvcmxkIQ==\" | $base64.from",
)]
struct FromSignature {
    #[unnamed()]
    #[description("the data to read: a string or binary is the data itself, a binary_stream is read to its end, and a glob or regex reads the files it matches (use `$path.read` for one named file). If unspecified, reads from the input pipe.")]
    files: Vec<BinaryInput>,
    #[allowed("standard", "urlsafe")]
    #[default("standard")]
    #[description("base64 encoding style to use.")]
    alphabet: String,
}

pub fn from(mut context: CommandContext) -> CrushResult<()> {
    let cfg = FromSignature::parse(context.remove_arguments(), &context.global_state.printer())?;
    // A string argument is the data itself: if parsing it fails and it names a file,
    // the error says how to read that file instead.
    let hint = PathHint::new("$base64.from", &cfg.files);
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
    let mut bufout = [0; 1024 * 3];
    let codec = codec(&cfg.alphabet)?;

    loop {
        let (pos, done) = fill_buffer(&mut reader, &mut bufin)?;
        if pos > 0 {
            // The input is arbitrary external data: invalid Base64 is a data error,
            // not a reason to panic this worker thread.
            let written = codec
                .decode_slice(&bufin[0..pos], &mut bufout)
                .or_else(|e| data_error(format!("Invalid base64 input: {}", e)))?;
            // A reader that has gone away (nothing downstream reads the result) is
            // the normal signal to stop, not a failure -- the same as every other
            // binary writer (see `ChannelWriter::write`). `write_all`, since a pipe
            // write may be partial.
            match writer.write_all(&bufout[0..written]) {
                Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => return Ok(()),
                r => r?,
            }
        }
        if done {
            break;
        }
    }
    Ok(())
}

#[signature(
    io.base64.to,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::BinaryInputStream),
    short = "Write specified binary or string as Base64.",
    long = "If no file is specified, produce a binary stream as output.",
    long = "",
    long = "The standard alphabet follows RFC 4648, and uses `a`-`z`, `A`-`Z`, `0`-`9`, `+`, and `/`. The urlsafe alphabet uses `a-`z, `A`-`Z`, `0`-`9`, `-`, and `.`. Both use `=` for padding.",
    example = "# Will output aGVsbG8sIHdvcmxkIQ==",
    example = "\"hello, world!\" | $base64.to",
)]
struct To {
    #[description("the file to write to. Write to output if no file is specified.")]
    file: Option<Files>,
    #[allowed("standard", "urlsafe")]
    #[default("standard")]
    #[description("base64 encoding style to use.")]
    alphabet: String,
}

/// Reads from `r` into `buf` until either `buf` is completely full or `r` reaches EOF
/// (a `read` returning `0`) -- a plain `Read::read` can return fewer bytes than asked
/// for even mid-stream, so both `from`'s own decode loop and `to`'s own encode loop
/// need to keep calling it until one of those two conditions holds. Returns how many
/// bytes of `buf` were filled, and whether EOF was reached.
fn fill_buffer<R: Read + ?Sized>(r: &mut R, buf: &mut [u8]) -> CrushResult<(usize, bool)> {
    let mut pos = 0;
    loop {
        let read = r.read(&mut buf[pos..])?;
        if read == 0 {
            return Ok((pos, true));
        }
        pos += read;
        if pos == buf.len() {
            return Ok((pos, false));
        }
    }
}

fn codec(name: &str) -> CrushResult<GeneralPurpose> {
    match name {
        "standard" => Ok(base64::prelude::BASE64_STANDARD),
        "urlsafe" => Ok(base64::prelude::BASE64_URL_SAFE),
        _ => command_error(format!("Unknown base64 alphabet `{}`", name)),
    }
}

pub fn to(mut context: CommandContext) -> CrushResult<()> {
    let cfg = To::parse(context.remove_arguments(), &context.global_state.printer())?;
    let command_handle = context.command_handle().clone();
    let mut out = files::writer(cfg.file, context.output, &command_handle)?;
    let codec = codec(&cfg.alphabet)?;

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
            let res = codec.encode(input);
            out.write(res.as_bytes())?;
        }
        Value::BinaryInputStream(mut stream) => {
            let mut buf = [0; 1024 * 3];
            let mut buf2 = [0; 1024 * 4];
            loop {
                let (pos, done) = fill_buffer(&mut *stream, &mut buf)?;
                if pos > 0 {
                    let written = codec.encode_slice(&buf[0..pos], &mut buf2).unwrap();
                    out.write(&buf2[0..written])?;
                }
                if done {
                    break;
                }
            }
        }
        v => {
            return command_error(format!(
                "Expected a binary stream or a string, encountered `{}`.",
                v.value_type().brief().to_string()
            ));
        }
    }
    Ok(())
}

static BASE64_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "from" => Entry::Value(|| Ok(Value::Command(FromSignature::create_command()))),
    "to" => Entry::Value(|| Ok(Value::Command(To::create_command()))),
};

pub fn declare(root: &mut ScopeLoader) -> CrushResult<()> {
    root.create_lazy_namespace(
        "base64",
        "Base64 conversions.",
        Some(
            "Base64 text encoding of binary data, in either the standard or URL-safe alphabet \
             -- `$base64.to` encodes, `$base64.from` decodes."
                .into(),
        ),
        &BASE64_COMMANDS,
    )?;
    Ok(())
}
