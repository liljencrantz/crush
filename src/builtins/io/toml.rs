use crate::builtins::external_error::ToCrushError;
use crate::lang::signature::binary_input::ToReader;
use crate::lang::state::contexts::CommandContext;
use crate::{lang::errors::CrushError, lang::value::Value};
use std::io::{BufReader, Read, Write};

use crate::lang::command::OutputType::Unknown;
use crate::lang::errors::{CrushResult, error};
use crate::lang::signature::binary_input::{BinaryInput, PathHint};
use crate::lang::signature::files;
use crate::lang::signature::files::Files;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::ScopeLoader;
use crate::lang::data::r#struct::Struct;
use signature::signature;
use std::convert::{From, TryFrom};

fn from_toml(toml_value: &toml::Value) -> CrushResult<Value> {
    match toml_value {
        toml::Value::Boolean(b) => Ok(Value::Bool(*b)),
        toml::Value::Float(f) => Ok(Value::Float(*f)),
        toml::Value::Integer(f) => Ok(Value::Integer(*f as i128)),
        toml::Value::String(s) => Ok(Value::from(s.as_str())),
        toml::Value::Array(arr) => {
            let lst = arr
                .iter()
                .map(|v| from_toml(v))
                .collect::<CrushResult<Vec<Value>>>()?;
            super::list_to_value(lst)
        }
        toml::Value::Table(t) => Ok(Value::Struct(Struct::new(
            t.iter()
                .map(|(k, v)| (k, from_toml(v)))
                .map(|(k, v)| match v {
                    Ok(vv) => Ok((k.to_string(), vv)),
                    Err(e) => Err(e),
                })
                .collect::<Result<Vec<(String, Value)>, CrushError>>()?,
            None,
        ))),
        toml::Value::Datetime(_) => {
            unimplemented!(
                "Dates in the TOML library are currently opaque blobs, dates are unsupported"
            );
        }
    }
}

#[signature(
    io.toml.from,
    can_block = true,
    needs_scope = false,
    output = Unknown,
    short = "Parse toml format.",
    long = "Input is a string, binary or binary stream, or files matched by a glob or regex; use `$path.read` to read a named file. All Toml types except datetime are supported. Datetime is not supported because the rust toml library currently doesn't support accessing the internal state of a datetime.",
    long = "",
    long = "When deserializing a list, `$toml.from` will try to infer the type of the list. If all of the elements of the list are of the same type, the list will be parametrized to the same type. If all elements are objects, and all objects have the same set of fields with the same types, the list will be turned into a table.",
    example = "$path.read ./Cargo.toml | $toml.from")]
struct FromSignature {
    #[unnamed()]
    #[description("the data to read: a string or binary is the data itself, a binary_stream is read to its end, and a glob or regex reads the files it matches (use `$path.read` for one named file). If unspecified, reads from the input pipe.")]
    files: Vec<BinaryInput>,
}

fn from(mut context: CommandContext) -> CrushResult<()> {
    let cfg = FromSignature::parse(context.remove_arguments(), &context.global_state.printer())?;
    // A string argument is the data itself: if parsing it fails and it names a file,
    // the error says how to read that file instead.
    let hint = PathHint::new("$toml.from", &cfg.files);
    hint.apply(from_parsed(context, cfg))
}

fn from_parsed(context: CommandContext, cfg: FromSignature) -> CrushResult<()> {
    let command_handle = context.command_handle().clone();
    let mut reader = BufReader::new(cfg.files.to_reader(context.input, &command_handle)?);
    let mut v = Vec::new();

    reader.read_to_end(&mut v)?;
    let v = match std::str::from_utf8(&v) {
        Ok(s) => Ok::<toml::Value, CrushError>(toml::from_str(s).to_crush("SerdeTomlError")?),
        Err(e) => Err(e.into()),
    }?;
    let crush_value = from_toml(&v)?;
    context.output.send(crush_value)?;
    Ok(())
}

/// `value`, already materialized (see where it is called), as toml: every stream in it
/// has been read, and it contains no cycle, so this recursion ends.
fn to_toml(value: Value) -> CrushResult<toml::Value> {
    match value {
        Value::String(s) => Ok(toml::Value::from(s.as_ref())),

        Value::Integer(i) => Ok(toml::Value::from(i64::try_from(i)?)),

        Value::List(l) => Ok(toml::Value::Array(
            l.iter()
                .map(|v| match v {
                    Value::Empty => error(
                        "TOML has no null value, and an `empty` list element can't be omitted \
                         without changing the list's meaning, so it can't be serialized to TOML.",
                    ),
                    v => to_toml(v),
                })
                .collect::<CrushResult<Vec<_>>>()?,
        )),

        Value::Table(t) => {
            let types = t.types().to_vec();
            let structs = t
                .iter()
                .map(|r| r.clone().into_struct(&types))
                .map(|s| to_toml(Value::Struct(s)))
                .collect::<CrushResult<Vec<_>>>()?;
            Ok(toml::Value::Array(structs))
        }

        Value::Bool(b) => Ok(toml::Value::from(b)),

        Value::Float(f) => Ok(toml::Value::from(f)),

        Value::Struct(s) => {
            let mut map = toml::map::Map::new();
            for (k, v) in s.local_elements() {
                // TOML has no null value: a missing key is its only way of saying "no
                // value", so an empty field is omitted rather than written.
                if let Value::Empty = v {
                    continue;
                }
                map.insert(k.to_string(), to_toml(v)?);
            }
            Ok(toml::Value::Table(map))
        }

        Value::Duration(d) => Ok(toml::Value::from(d.num_seconds())),

        Value::Time(t) => Ok(toml::Value::from(t.to_rfc3339())),

        Value::Binary(b) => Ok(toml::Value::from(b.to_vec())),

        Value::Empty => error(
            "TOML has no null value, so an `empty` value can only be serialized to TOML as an \
             omitted struct field, not on its own.",
        ),

        Value::BinaryInputStream(_) => panic!("Impossible"),

        Value::TableInputStream(_) => panic!("Impossible"),

        v => error(&format!("Unsupported data type `{}`.", v.value_type())),
    }
}

#[signature(
    io.toml.to,
    can_block = true,
    needs_scope = false,
    output = Unknown,
    dynamic_output = files::writer_dynamic_output,
    short = "Serialize to toml format.",
    long = "If no file is specified, output is returned as a BinaryStream. The following Crush types are supported: File, string, integer, float, bool, list, table, table_input_stream, struct, time, duration, binary and binary_stream.",
    long = "",
    long = "When serializing a list, some types have to be squashed, because toml does not have all the same types that Crush does:",
    long = "* `time` values are turned into strings in the RFC 3339 format.",
    long = "* `duration` values are turned into the integer number of seconds in the duration.",
    long = "* `empty` struct fields (and empty table cells) are omitted, since TOML has no null value. An `empty` value anywhere else (a list element, or the whole document) is an error.",
    example = "$(files)[0] | $toml.to")]
struct To {
    #[unnamed()]
    #[description("destination file to write to. If unspecified, output is returned as a `binary_stream`.")]
    file: Option<Files>,
}

fn to(mut context: CommandContext) -> CrushResult<()> {
    let cfg: To = To::parse(context.remove_arguments(), &context.global_state.printer())?;
    let command_handle = context.command_handle().clone();
    let mut writer = files::writer(cfg.file, context.output, &command_handle)?;
    let serde_value = context.input.recv()?;
    // Materialized once, up front: reading every stream in it (a table stream becomes a
    // table, a binary stream a binary) and refusing a value that contains itself, which
    // the recursive conversion below couldn't finish. An instance converts as its fields
    // do; a class or a mixin can't be materialized, so it is an error.
    let toml_value = to_toml(serde_value.materialize()?)?;
    // toml::Value's own Display renders as a value literal (an inline table for
    // Value::Table, e.g. `{ a = 1, b = 2 }`), which isn't valid as a *document* --
    // toml::to_string is the document-level serializer, emitting `key = value` lines
    // (and `[section]` headers for nested tables) the way a parseable top-level TOML
    // file actually needs to look.
    let serialized = toml::to_string(&toml_value).to_crush("SerdeTomlSerError")?;
    writer.write(serialized.as_bytes())?;
    Ok(())
}

static TOML_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "from" => Entry::Value(|| Ok(Value::Command(FromSignature::create_command()))),
    "to" => Entry::Value(|| Ok(Value::Command(To::create_command()))),
};

pub fn declare(root: &mut ScopeLoader) -> CrushResult<()> {
    root.create_lazy_namespace(
        "toml",
        "TOML I/O.",
        Some(
            "TOML, a structured text format designed to be easy for humans to read and write \
             by hand, commonly used for configuration files."
                .into(),
        ),
        &TOML_COMMANDS,
    )?;
    Ok(())
}
