use crate::lang::command::OutputType::Known;
use crate::lang::errors::{CrushResult, data_error};
use crate::lang::signature::binary_input::BinaryInput;
use crate::lang::signature::binary_input::ToReader;
use crate::lang::signature::files;
use crate::lang::signature::files::Files;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::ScopeLoader;
use crate::lang::{data::table::ColumnType, data::table::Row, value::Value, value::ValueType};
use signature::signature;
use std::convert::From;
use std::io::{BufRead, BufReader};

static OUTPUT_TYPE: [ColumnType; 1] = [ColumnType::new("line", ValueType::String, "one line of input.")];

#[signature(
    io.lines.from,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::table_input_stream(&OUTPUT_TYPE)),
    short = "Read data (or input) as a table with one line of text per row."
)]
struct FromSignature {
    #[unnamed()]
    #[description("what to read: a string is the path of a file to read, a glob or regex reads every file it matches, a binary is the data itself, and a binary_stream is read to its end. If unspecified, reads the input pipe, where a string is the data itself.")]
    files: Vec<BinaryInput>,

    #[default(false)]
    #[description("do not emit empty lines.")]
    skip_empty_lines: bool,

    #[default(false)]
    #[description("strip whitespace from beginning and end of lines.")]
    strip_whitespace: bool,
}

pub fn from(mut context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&OUTPUT_TYPE)?;
    let cfg: FromSignature =
        FromSignature::parse(context.remove_arguments(), &context.global_state.printer())?;
    let command_handle = context.command_handle().clone();
    let mut reader = BufReader::new(cfg.files.to_reader(context.input, &command_handle)?);
    let mut bytes = Vec::new();

    loop {
        bytes.clear();
        reader.read_until(b'\n', &mut bytes)?;
        if bytes.is_empty() {
            break;
        }
        // Bytes that aren't valid UTF-8 become raw bytes in the string (see `\y`
        // in the language reference), so no line is lost or altered.
        let line = pua_escape::decode(&bytes);
        let mut s = if line.ends_with('\n') {
            &line[0..line.len() - 1]
        } else {
            &line[..]
        };
        if cfg.strip_whitespace {
            s = s.trim()
        }

        if line.len() > 0 || !cfg.skip_empty_lines {
            output.send(Row::new(vec![Value::from(s)]))?;
        }
    }
    Ok(())
}

#[signature(
    io.lines.to,
    can_block = true,
    needs_scope = false,
    dynamic_output = files::writer_dynamic_output,
    short = "Write specified stream of strings to a file (or convert to BinaryStream) separated by newlines."
)]
struct To {
    #[unnamed()]
    #[description("destination file to write to. If unspecified, output is returned as a `binary_stream`.")]
    file: Option<Files>,
}

pub fn to(mut context: CommandContext) -> CrushResult<()> {
    let cfg: To = To::parse(context.remove_arguments(), &context.global_state.printer())?;

    let mut input = context.input_stream()?;
    let command_handle = context.command_handle().clone();
    let mut out = crate::lang::signature::files::writer(cfg.file, context.output, &command_handle)?;
    if input.types().len() != 1 || input.types()[0].cell_type != ValueType::String {
        return data_error("Expected an input iterator containing a single column of type string.");
    }
    while let Some(row) = input.next_row()? {
        match Vec::from(row).remove(0) {
            Value::String(s) => {
                let mut bytes = pua_escape::encode_vec(&s);
                bytes.push(b'\n');
                out.write(&bytes)?;
            }
            _ => {
                return data_error(format!(
                    "Expected the `{}` column to be a string.",
                    input.types()[0].name()
                ));
            }
        }
    }
    Ok(())
}

static LINES_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "from" => Entry::Value(|| Ok(Value::Command(FromSignature::create_command()))),
    "to" => Entry::Value(|| Ok(Value::Command(To::create_command()))),
};

pub fn declare(root: &mut ScopeLoader) -> CrushResult<()> {
    root.create_lazy_namespace(
        "lines",
        "Line based I/O.",
        Some(
            "The simplest possible table: one string column, one row per line of text, split \
             on newlines."
                .into(),
        ),
        &LINES_COMMANDS,
    )?;
    Ok(())
}

