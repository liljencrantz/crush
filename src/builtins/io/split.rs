use crate::lang::command::OutputType::Known;
use crate::lang::errors::CrushResult;
use crate::lang::pipe::TableOutputStream;
use crate::lang::signature::binary_input::BinaryInput;
use crate::lang::signature::binary_input::ToReader;
use crate::lang::signature::text::{Text, optional_string};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::ScopeLoader;
use crate::lang::{data::table::ColumnType, data::table::Row, value::Value, value::ValueType};
use signature::signature;
use std::io::{BufRead, BufReader};

static OUTPUT_TYPE: [ColumnType; 1] = [ColumnType::new("token", ValueType::String, "one token of the split input.")];

#[signature(
    io.split.from,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::table_input_stream(&OUTPUT_TYPE)),
    short = "Read data (or input) as a table, split on the specified separator characters.",
)]
struct From {
    #[unnamed()]
    #[description("what to read: a string is the path of a file to read, a glob or regex reads every file it matches, a binary is the data itself, and a binary_stream is read to its end. If unspecified, reads the input pipe, where a string is the data itself.")]
    files: Vec<BinaryInput>,
    #[description("characters to split on.")]
    separator: Text,
    #[description("characters to trim from start and end of each token.")]
    trim: Option<Text>,
    #[default(false)]
    #[description("allow empty tokens.")]
    allow_empty: bool,
}

fn send(
    output: &TableOutputStream,
    trim: &Option<String>,
    allow_empty: bool,
    mut ptr: &str,
) -> CrushResult<()> {
    if let Some(t) = trim {
        ptr = ptr.trim_matches(|ch| t.contains(ch));
    }
    if allow_empty || !ptr.is_empty() {
        output.send(Row::new(vec![Value::from(ptr)]))
    } else {
        Ok(())
    }
}

pub fn from(mut context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&OUTPUT_TYPE)?;
    let cfg: From = From::parse(context.remove_arguments(), &context.global_state.printer())?;

    let separator = cfg.separator.as_string()?;
    let trim = optional_string(&cfg.trim)?;
    let command_handle = context.command_handle().clone();
    let mut reader = BufReader::new(cfg.files.to_reader(context.input, &command_handle)?);

    let mut buf = Vec::<u8>::new();
    let mut token = String::new();
    while reader.read_until(b'\n', &mut buf)? != 0 {
        // Bytes that aren't valid UTF-8 become raw bytes in the string (see `\y`
        // in the language reference).
        let s = pua_escape::decode(&buf);
        for c in s.chars() {
            if separator.contains(c) {
                send(&output, &trim, cfg.allow_empty, token.as_str())?;
                token.clear();
            } else {
                token.push(c);
            }
        }
        drop(s);
        buf.clear();
    }
    send(&output, &trim, cfg.allow_empty, token.as_str())?;
    Ok(())
}

static SPLIT_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "from" => Entry::Value(|| Ok(Value::Command(From::create_command()))),
};

pub fn declare(root: &mut ScopeLoader) -> CrushResult<()> {
    root.create_lazy_namespace(
        "split",
        "Configurable word splitting I/O.",
        Some(
            "Like `words`, but with a configurable separator instead of whitespace -- splits \
             input into a table with one string column, one row per field."
                .into(),
        ),
        &SPLIT_COMMANDS,
    )?;
    Ok(())
}
