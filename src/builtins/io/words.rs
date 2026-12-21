use crate::lang::command::OutputType::Known;
use crate::lang::errors::CrushResult;
use crate::lang::pipe::TableOutputStream;
use crate::lang::signature::binary_input::BinaryInput;
use crate::lang::signature::binary_input::ToReader;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::ScopeLoader;
use crate::lang::{data::table::ColumnType, data::table::Row, value::Value, value::ValueType};
use signature::signature;
use std::io::{BufRead, BufReader};

static OUTPUT_TYPE: [ColumnType; 1] = [ColumnType::new("word", ValueType::String, "one word of the input.")];

#[signature(
    io.words.from,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::table_input_stream(&OUTPUT_TYPE)),
    short = "Read input and split on word boundaries.",
    long = "Reads its arguments or the input pipe, splits the text on word boundaries, trims away punctuation and discards empty \"words\".",
)]
struct From {
    #[unnamed()]
    #[description("what to read: a string is the path of a file to read, a glob or regex reads every file it matches, a binary is the data itself, and a binary_stream is read to its end. If unspecified, reads the input pipe, where a string is the data itself.")]
    files: Vec<BinaryInput>,
}

fn send(output: &TableOutputStream, mut ptr: &str) -> CrushResult<()> {
    ptr = ptr.trim_matches(|c: char| c.is_ascii_punctuation());
    if !ptr.is_empty() {
        output.send(Row::new(vec![Value::from(ptr)]))
    } else {
        Ok(())
    }
}

pub fn from(mut context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&OUTPUT_TYPE)?;
    let cfg = From::parse(context.remove_arguments(), &context.global_state.printer())?;

    let command_handle = context.command_handle().clone();
    let mut reader = BufReader::new(cfg.files.to_reader(context.input, &command_handle)?);

    let mut buf = Vec::<u8>::new();
    let mut token = String::new();
    while reader.read_until(b'\n', &mut buf)? != 0 {
        // Bytes that aren't valid UTF-8 become raw bytes in the string (see `\y`
        // in the language reference).
        let s = pua_escape::decode(&buf);
        for c in s.chars() {
            if c.is_whitespace() {
                send(&output, token.as_str())?;
                token.clear();
            } else {
                token.push(c);
            }
        }
        drop(s);
        buf.clear();
    }
    send(&output, token.as_str())?;
    Ok(())
}

static WORDS_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "from" => Entry::Value(|| Ok(Value::Command(From::create_command()))),
};

pub fn declare(root: &mut ScopeLoader) -> CrushResult<()> {
    root.create_lazy_namespace(
        "words",
        "Word splitting I/O.",
        Some(
            "Splits input on whitespace into a table with one string column, one row per word. \
             See `split` for a configurable separator instead of whitespace."
                .into(),
        ),
        &WORDS_COMMANDS,
    )?;
    Ok(())
}
