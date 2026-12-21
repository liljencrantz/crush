use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::state::contexts::CommandContext;
use crate::lang::{data::table::Row, value::Value};
use std::{io::BufReader, io::prelude::*};

use crate::lang::data::table::ColumnType;
use crate::lang::command::OutputType::Unknown;
use crate::lang::errors::{CrushResult, data_error};
use crate::lang::signature::files;
use crate::lang::signature::files::Files;
use std::borrow::Cow;

use crate::lang::ordered_string_map::OrderedStringMap;
use crate::lang::signature::binary_input::{BinaryInput, PathHint};
use crate::lang::signature::binary_input::ToReader;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::ScopeLoader;
use crate::lang::value::ValueType;
use crate::lang::value::value_type::ValueTypeExt;
use signature::signature;

/// The names of `From`'s own fields other than `columns` -- every other named argument is
/// a caller-defined column, collected into `columns` by the `#[named()]` fallback (see
/// the `From` struct below).
const NON_COLUMN_ARGUMENTS: [&str; 3] = ["separator", "head", "trim"];

/// Computes `$csv.from`'s real output type: a `table_input_stream` whose columns are
/// exactly the caller's `name=type` arguments (e.g. `name=$string age=$integer`), in the
/// order given -- the static `output` a `#[signature(...)]` command would otherwise
/// declare can't express this, since the columns depend entirely on how the command was
/// called. Falls back to `Unknown` if any column's type isn't yet resolvable (e.g. it
/// came from a command substitution rather than a literal type), and rejects a column
/// argument whose value could never be a type at all.
fn from_dynamic_output(
    _receiver: Option<crate::lang::argument::ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let mut columns = Vec::new();
    for arg in arguments {
        let Some(name) = &arg.argument_type else {
            continue;
        };
        if NON_COLUMN_ARGUMENTS.contains(&name.as_str()) {
            continue;
        }
        match &arg.value {
            ArgumentValue::Value(v) => match v.as_type() {
                Ok(t) => columns.push(ColumnType::new_from_string(
                    name.clone(),
                    (*t).clone(),
                    "a column defined by the caller.".to_string(),
                )),
                Err(e) => {
                    return arg.error(format!(
                        "Column `{}` must be given a type, e.g. `{}=$string`: {}",
                        name,
                        name,
                        e.message()
                    ));
                }
            },
            ArgumentValue::Unknown | ArgumentValue::Type(_) => {
                return Ok(OutputType::Unknown);
            }
        }
    }
    if columns.is_empty() {
        Ok(OutputType::Unknown)
    } else {
        Ok(OutputType::Known(ValueType::TableInputStream(columns.into())))
    }
}

#[signature(
    io.csv.from,
    needs_scope = false,
    example = "$path.read ./people.csv | $csv.from separator=\",\" head=1 name=$string age=$integer nick=$string",
    short = "Parse CSV data.",
    long = "Fields starting with `\"` are quoted fields (RFC 4180 style): they may contain the separator and line breaks, and `\"\"` inside them is a literal quote. Both `\\n` and `\\r\\n` line endings are accepted.",
    long = "",
    long = "For a nullable column type such as `$(one_of $float $empty)`, an empty field is read as `empty`, while a quoted empty field (`\"\"`) is an empty string -- the same convention `$csv.to` writes.",
    dynamic_output = from_dynamic_output,
)]
struct From {
    #[unnamed()]
    #[description("the data to read: a string or binary is the data itself, a binary_stream is read to its end, and a glob or regex reads the files it matches (use `$path.read` for one named file). If unspecified, reads from the input pipe.")]
    files: Vec<BinaryInput>,
    #[named()]
    #[description("name and type of all columns.")]
    columns: OrderedStringMap<ValueType>,
    #[description("column separator.")]
    #[default(',')]
    separator: char,
    #[default(0usize)]
    #[description("skip this many lines of input from the beginning.")]
    head: usize,
    #[description("trim this character from start and end of every unquoted value.")]
    trim: Option<char>,
}

fn from(mut context: CommandContext) -> CrushResult<()> {
    let cfg = From::parse(context.remove_arguments(), &context.global_state.printer())?;
    // A string argument is the data itself: if parsing it fails and it names a file,
    // the error says how to read that file instead.
    let hint = PathHint::new("$csv.from", &cfg.files);
    hint.apply(from_parsed(context, cfg))
}

fn from_parsed(context: CommandContext, cfg: From) -> CrushResult<()> {
    let columns = cfg
        .columns
        .iter()
        .map(|(k, v)| ColumnType::new_from_string(k.clone(), v.clone(), "a column defined by the caller.".to_string()))
        .collect::<Vec<_>>();
    let output = context.initialize_output(&columns)?;
    let command_handle = context.command_handle().clone();

    let mut reader = BufReader::new(cfg.files.to_reader(context.input, &command_handle)?);

    let mut line = String::new();
    for _ in 0..cfg.head {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(());
        }
    }

    while let Some(fields) = read_record(&mut reader, cfg.separator)? {
        if fields.len() != columns.len() {
            return data_error(format!(
                "Wrong number of columns in CSV file: expected {}, got {}.",
                columns.len(),
                fields.len()
            ));
        }
        let cells = fields
            .iter()
            .zip(columns.iter())
            .map(|(field, column)| parse_cell(field, &column.cell_type, cfg.trim))
            .collect::<CrushResult<Vec<Value>>>()?;
        output.send(Row::new(cells))?;
    }
    Ok(())
}

/// One field of a CSV record, after unquoting.
struct Field {
    text: String,
    /// Whether the field was written as a quoted field (`"..."`) in the input.
    quoted: bool,
}

/// Reads one RFC 4180-style record from `reader`, or `None` at end of input.
///
/// A field that starts with `"` is a quoted field: it ends at the next lone `"`, a
/// doubled `""` inside it is a literal quote, and it may contain the separator and line
/// breaks (in which case the record continues onto the next line). A `"` anywhere else
/// is just an ordinary character. Both `\n` and `\r\n` line endings are accepted.
fn read_record(reader: &mut impl BufRead, separator: char) -> CrushResult<Option<Vec<Field>>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut fields = Vec::new();
    let mut text = String::new();
    let mut quoted = false;
    let mut in_quotes = false;
    let mut at_field_start = true;
    loop {
        let mut chars = line.chars().peekable();
        while let Some(c) = chars.next() {
            if in_quotes {
                if c == '"' {
                    if chars.peek() == Some(&'"') {
                        chars.next();
                        text.push('"');
                    } else {
                        in_quotes = false;
                    }
                } else {
                    text.push(c);
                }
            } else if c == separator {
                fields.push(Field { text: std::mem::take(&mut text), quoted });
                quoted = false;
                at_field_start = true;
                continue;
            } else if c == '"' && at_field_start {
                quoted = true;
                in_quotes = true;
            } else if c == '\n' || (c == '\r' && matches!(chars.peek(), Some('\n') | None)) {
                // The record's own line terminator, not part of any field.
            } else {
                text.push(c);
            }
            at_field_start = false;
        }
        if !in_quotes {
            break;
        }
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return data_error("Unterminated quoted field at end of CSV input.");
        }
    }
    fields.push(Field { text, quoted });
    Ok(Some(fields))
}

/// Parses one field into a value of the column's type. A quoted empty field (`""`) is
/// an explicitly empty *string*, so for a nullable `one_of(..., empty)` column it is
/// parsed against the non-`empty` member types, while an unquoted empty field is
/// `empty` -- the same convention `$csv.to` writes, so both round-trip.
fn parse_cell(field: &Field, cell_type: &ValueType, trim: Option<char>) -> CrushResult<Value> {
    if field.quoted {
        if let (true, ValueType::OneOf(types)) = (field.text.is_empty(), cell_type) {
            let non_empty = types
                .iter()
                .filter(|t| **t != ValueType::Empty)
                .cloned()
                .collect::<Vec<_>>();
            if !non_empty.is_empty() {
                return ValueType::OneOf(Cow::Owned(non_empty)).parse("");
            }
        }
        cell_type.parse(&field.text)
    } else {
        match trim {
            Some(c) => cell_type.parse(field.text.trim_matches(c)),
            None => cell_type.parse(&field.text),
        }
    }
}

#[signature(
    io.csv.to,
    can_block = true,
    needs_scope = false,
    output = Unknown,
    dynamic_output = files::writer_dynamic_output,
    example = "$host.procs | select pid name | $csv.to procs.csv",
    short = "Serialize a table to CSV format.",
    long = "Writes a header row of column names (unless `header=$false`), then one row per input row, separated by `\\n`. Fields containing the separator, a `\"` or a line break are quoted, with embedded quotes doubled.",
    long = "",
    long = "Cells are written in the form `$csv.from` parses back:",
    long = "* `empty` values are written as an empty field, while an empty string is written as `\"\"`, so a nullable `one_of(..., $empty)` column round-trips both.",
    long = "* `bool` values are written as `true`/`false`.",
    long = "* `time` values are written in the RFC 3339 format.",
    long = "* `duration` values are written as the integer number of seconds in the duration.",
    long = "* lists, dicts, structs, tables, binary data and other values with no single-field text form are an error.",
)]
struct To {
    #[unnamed()]
    #[description("destination file to write to. If unspecified, output is returned as a `binary_stream`.")]
    file: Option<Files>,
    #[description("column separator.")]
    #[default(',')]
    separator: char,
    #[description("write a header row of column names first.")]
    #[default(true)]
    header: bool,
}

fn to(mut context: CommandContext) -> CrushResult<()> {
    let cfg: To = To::parse(context.remove_arguments(), &context.global_state.printer())?;
    if matches!(cfg.separator, '"' | '\n' | '\r') {
        return data_error("The CSV separator can't be a quote or a line break.");
    }
    let mut input = context.input_stream()?;
    let command_handle = context.command_handle().clone();
    let mut writer = files::writer(cfg.file, context.output, &command_handle)?;

    if cfg.header {
        let names = input
            .types()
            .iter()
            .map(|c| quote_field(c.name(), cfg.separator))
            .collect::<Vec<_>>();
        write_record(&mut writer, &names, cfg.separator)?;
    }
    while let Some(row) = input.next_row()? {
        let fields = Vec::from(row)
            .into_iter()
            .map(|v| {
                Ok(match format_cell(v)? {
                    Some(text) => quote_field(&text, cfg.separator),
                    None => String::new(),
                })
            })
            .collect::<CrushResult<Vec<String>>>()?;
        write_record(&mut writer, &fields, cfg.separator)?;
    }
    Ok(())
}

fn write_record(writer: &mut impl Write, fields: &[String], separator: char) -> CrushResult<()> {
    let mut line = fields.join(separator.encode_utf8(&mut [0u8; 4]));
    line.push('\n');
    writer.write_all(line.as_bytes())?;
    Ok(())
}

/// Quotes a field if it needs it (contains the separator, a quote or a line break, or
/// is empty -- see `format_cell` for why an empty string is quoted).
fn quote_field(text: &str, separator: char) -> String {
    if text.is_empty() {
        "\"\"".to_string()
    } else if text.contains(|c| c == separator || c == '"' || c == '\n' || c == '\r') {
        format!("\"{}\"", text.replace('"', "\"\""))
    } else {
        text.to_string()
    }
}

/// The text a cell is written as, in the form `ValueTypeExt::parse` (what `$csv.from`
/// uses) reads back, or `None` for `empty` -- written as a bare, unquoted empty field,
/// as opposed to an empty string, which `quote_field` writes as `""`.
fn format_cell(value: Value) -> CrushResult<Option<String>> {
    Ok(Some(match value {
        Value::Empty => return Ok(None),
        Value::String(s) => s.to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Float(f) => f.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Glob(g) => g.to_string(),
        Value::Regex(r) => r.0.clone(),
        Value::Time(t) => t.to_rfc3339(),
        Value::Duration(d) => d.num_seconds().to_string(),
        v => {
            return data_error(format!(
                "Can't write a value of type `{}` as a CSV field.",
                v.value_type().brief()
            ));
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};
    use std::sync::Arc;

    fn column_arg(name: &str, value: ArgumentValue) -> ValidationArgument {
        ValidationArgument {
            argument_type: Some(name.to_string()),
            switch_style: SwitchStyle::None,
            value,
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    #[test]
    fn computes_columns_from_named_type_arguments() {
        let args = vec![
            column_arg("separator", ArgumentValue::Value(Value::from(','))),
            column_arg("name", ArgumentValue::Value(Value::Type(ValueType::String.into()))),
            column_arg("age", ArgumentValue::Value(Value::Type(ValueType::Integer.into()))),
        ];
        match from_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::TableInputStream(columns)) => {
                assert_eq!(columns.len(), 2);
                assert_eq!(columns[0].name(), "name");
                assert_eq!(columns[0].cell_type, ValueType::String);
                assert_eq!(columns[1].name(), "age");
                assert_eq!(columns[1].cell_type, ValueType::Integer);
            }
            other => panic!("expected a known table_input_stream, got {:?}", other),
        }
    }

    #[test]
    fn no_column_arguments_is_unknown() {
        let args = vec![column_arg(
            "separator",
            ArgumentValue::Value(Value::from(',')),
        )];
        match from_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown, got {:?}", other),
        }
    }

    #[test]
    fn unresolved_column_type_falls_back_to_unknown() {
        let args = vec![column_arg("name", ArgumentValue::Type(ValueType::String))];
        match from_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown, got {:?}", other),
        }
    }

    #[test]
    fn non_type_column_value_is_an_error() {
        let args = vec![column_arg("name", ArgumentValue::Value(crate::value_literal!("oops")))];
        assert!(from_dynamic_output(None, PipeInputType::None, &args).is_err());
    }
}

static CSV_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "from" => Entry::Value(|| Ok(Value::Command(From::create_command()))),
    "to" => Entry::Value(|| Ok(Value::Command(To::create_command()))),
};

pub fn declare(root: &mut ScopeLoader) -> CrushResult<()> {
    root.create_lazy_namespace(
        "csv",
        "CSV I/O.",
        Some(
            "Comma-separated tabular text, a widely used plain-text interchange format for \
             spreadsheets and databases. Unlike most other `io` formats, `$csv.from` needs the \
             column names and types given explicitly, since a CSV file's header row (if any) \
             carries only names, never types; the separator character defaults to `,` but can \
             be any character. Quoted fields (RFC 4180 style) are supported in both directions. \
             A nullable column type like `$(one_of $integer $empty)` reads an empty field as \
             `empty`, and `$csv.to` writes `empty` back as an empty field."
                .into(),
        ),
        &CSV_COMMANDS,
    )?;
    Ok(())
}
