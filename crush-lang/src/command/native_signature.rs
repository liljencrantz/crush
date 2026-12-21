//! JSON parsing for a native command's `.signature` file (see
//! `docs/superpowers/specs/2026-11-22-native-commands-design.md`, "The signature file"),
//! including a codec for `ValueType` used throughout it.
//!
//! `ValueType` has a `Display` impl (`types/src/value_type.rs`) but no corresponding
//! `FromStr`, and there is no standalone, non-evaluating value-type grammar anywhere else in
//! crush -- a type annotation in ordinary script syntax only ever resolves to a `ValueType`
//! by actually running `list`/`dict`/`table_input_stream`/etc. as real commands through the
//! full interpreter. This module is that grammar, scoped exactly to what the design spec's
//! "The signature file" section defines:
//!
//! - Every scalar `ValueType` (`string`, `integer`, `float`, `bool`, `duration`, `time`,
//!   `glob`, `regex`, `binary`, `any`, `empty`), and `struct` (any struct, with
//!   no declared fields, the same as the builtin `$struct` type), is its own bare JSON
//!   string, spelled
//!   the same way `ValueType`'s own `Display` impl spells it. Note this means the regex type
//!   is spelled `"re"`, not `"regex"` -- that's `ValueType::Regex`'s actual `Display`/
//!   `simple_name()` output (and the real name of the builtin type, `$re`), even though the
//!   spec's own prose refers to it informally as "regex".
//! - `{"list": <value-type>}` -- a list of the given element type; the bare string `"list"`
//!   is the unparametrized list type (`$list`), which accepts any list.
//! - `{"dict": [<key-type>, <value-type>]}`; the bare string `"dict"` is the unparametrized
//!   dict type (`$dict`).
//! - `{"table"|"table_input_stream"|"table_output_stream": [<column>...]}`, where each
//!   `<column>` is `{"name": string, "type": <value-type>, "description": string
//!   (optional)}`.
//! - `{"struct": {"fields": [<column>...]}}` --
//!   a struct with declared fields (columns as for tables); the bare string `"struct"` is the
//!   struct with none.
//! - `{"one_of": [<value-type>...]}`, mirroring `ValueType::OneOf`.
//!
//! Anything else (`Type`, `Scope`, `Command`, `BinaryInputStream`, ...) is simply
//! unsupported: `value_type_from_json` returns a `CrushResult::Err` for it, since its input
//! is untrusted file content and must never panic. `value_type_to_json` only needs to handle
//! the variants above -- nothing in this feature ever constructs one of the unsupported
//! variants to encode -- so it reaches for `unreachable!()` on anything else instead.
//!
//! A signature may also name a helper: `"helper": "<file name>"` (a sibling binary of the
//! command's own executable, never a path), plus `"dynamic_output": bool` and
//! `"custom_completion": bool` (both default false) saying what the helper answers. A helper
//! needs at least one flag, and a flag needs a helper.
//!
//! This module also parses the rest of a `.signature` file (command-level `short_help`/
//! `long_help`/`output`/`examples`, plus the `parameters` array) into a `NativeSignature`,
//! via `parse_signature`. The JSON is walked by hand into `NativeSignature`/`Parameter`/
//! `OutputType` rather than deriving `serde::Deserialize` directly onto those types: they're
//! crush's own internal command-metadata types, with fields (`Value`, `ValueType`) that have
//! no existing `Deserialize` impl of their own, and forcing one onto them for this one caller
//! would be more coupling than it's worth. A parameter's `default`/`allowed` field is a JSON
//! *value literal*, never an expression to evaluate (unlike a closure's own `|$x = $(expr)|`)
//! -- see the design doc's "What's left to the builder" note for why. Plain JSON scalars
//! (string/number/bool) map directly to the matching crush scalar `Value`; a parameter whose
//! declared `type` is `glob`/`regex`/`duration` instead has its JSON string go through
//! that one type's own existing literal-lexing (`Node::parse_duration_literal`, the same
//! `unescape_raw`/`regex::Regex::new` calls `Node::compile` itself uses
//! for an unquoted glob/regex literal) -- reusing real, existing string-to-value parsing
//! for each of those types, rather than writing a second, parallel parser. `time` has no such
//! literal syntax anywhere in crush (no `Node::Time`/`Token::Time` exists at all -- unlike
//! duration/glob/regex, a `time` value is only ever produced by running `$time.parse`/
//! `$time.now` for real), so a `time`-typed `default`/`allowed` is simply rejected with a
//! `CrushResult::Err` rather than inventing a one-off format to parse. JSON `null` is
//! `$empty`, for an optional parameter of such a type: e.g. a
//! `{"one_of": ["time", "empty"]}` parameter defaulting to `null` is simply not given.

use crate::lang::any_str::AnyStr;
use crate::lang::ast::node::Node;
use crate::lang::command::{OutputType, Parameter};
use crate::lang::data::table::ColumnType;
use crate::lang::errors::{CrushResult, data_error};
use crate::lang::value::{Value, ValueType};
use crate::util::glob::Glob;
use serde_json::Value as Json;
use std::borrow::Cow;

/// Encodes a `ValueType` into the JSON grammar described in this module's own doc comment.
pub fn value_type_to_json(t: &ValueType) -> Json {
    match t {
        ValueType::String => Json::String("string".to_string()),
        ValueType::Integer => Json::String("integer".to_string()),
        ValueType::Float => Json::String("float".to_string()),
        ValueType::Bool => Json::String("bool".to_string()),
        ValueType::Duration => Json::String("duration".to_string()),
        ValueType::Time => Json::String("time".to_string()),
        ValueType::Glob => Json::String("glob".to_string()),
        ValueType::Regex => Json::String("re".to_string()),
        ValueType::Binary => Json::String("binary".to_string()),
        ValueType::Any => Json::String("any".to_string()),
        ValueType::Empty => Json::String("empty".to_string()),
        ValueType::Struct(s) if s.is_empty() => Json::String("struct".to_string()),
        ValueType::Struct(s) => {
            let mut inner = serde_json::Map::new();
            inner.insert(
                "fields".to_string(),
                Json::Array(s.fields.iter().map(column_type_to_json).collect()),
            );
            let mut map = serde_json::Map::new();
            map.insert("struct".to_string(), Json::Object(inner));
            Json::Object(map)
        }
        ValueType::List(None) => Json::String("list".to_string()),
        ValueType::Dict(None) => Json::String("dict".to_string()),
        ValueType::List(Some(element)) => {
            let mut map = serde_json::Map::new();
            map.insert("list".to_string(), value_type_to_json(element));
            Json::Object(map)
        }
        ValueType::Dict(Some((key, value))) => {
            let mut map = serde_json::Map::new();
            map.insert(
                "dict".to_string(),
                Json::Array(vec![value_type_to_json(key), value_type_to_json(value)]),
            );
            Json::Object(map)
        }
        ValueType::Table(columns) => table_shape_to_json("table", columns),
        ValueType::TableInputStream(columns) => table_shape_to_json("table_input_stream", columns),
        ValueType::TableOutputStream(columns) => {
            table_shape_to_json("table_output_stream", columns)
        }
        ValueType::OneOf(types) => {
            let mut map = serde_json::Map::new();
            map.insert(
                "one_of".to_string(),
                Json::Array(types.iter().map(value_type_to_json).collect()),
            );
            Json::Object(map)
        }
        _ => unreachable!(
            "value_type_to_json called with a ValueType variant the native-command signature \
             grammar doesn't support: {:?}",
            t
        ),
    }
}

fn table_shape_to_json(key: &str, columns: &[ColumnType]) -> Json {
    let mut map = serde_json::Map::new();
    map.insert(
        key.to_string(),
        Json::Array(columns.iter().map(column_type_to_json).collect()),
    );
    Json::Object(map)
}

fn column_type_to_json(c: &ColumnType) -> Json {
    let mut map = serde_json::Map::new();
    map.insert("name".to_string(), Json::String(c.name().to_string()));
    map.insert("type".to_string(), value_type_to_json(&c.cell_type));
    if !c.help().is_empty() {
        map.insert(
            "description".to_string(),
            Json::String(c.help().to_string()),
        );
    }
    Json::Object(map)
}

/// Decodes a `ValueType` from the JSON grammar described in this module's own doc comment.
/// Returns a `CrushResult::Err` (never panics) for anything outside that grammar, since the
/// JSON this parses ultimately comes from an on-disk `.signature` file.
pub fn value_type_from_json(v: &Json) -> CrushResult<ValueType> {
    match v {
        Json::String(s) => match s.as_str() {
            "string" => Ok(ValueType::String),
            "integer" => Ok(ValueType::Integer),
            "float" => Ok(ValueType::Float),
            "bool" => Ok(ValueType::Bool),
            "duration" => Ok(ValueType::Duration),
            "time" => Ok(ValueType::Time),
            "glob" => Ok(ValueType::Glob),
            "re" => Ok(ValueType::Regex),
            "binary" => Ok(ValueType::Binary),
            "any" => Ok(ValueType::Any),
            "empty" => Ok(ValueType::Empty),
            "struct" => Ok(ValueType::empty_struct()),
            "list" => Ok(ValueType::List(None)),
            "dict" => Ok(ValueType::Dict(None)),
            // The `file` type is gone: a path is a string. A signature naming it was
            // installed by an older crush, and rebuilding it fixes that.
            "file" => data_error(
                "The value type `file` in this native command signature no longer exists (a path \
                 is a plain string now): the command was installed by an older crush. Reinstall it \
                 with `scripts/install.sh`",
            ),
            other => data_error(format!(
                "Unknown value type `{}` in native command signature",
                other
            )),
        },
        Json::Object(map) => {
            if map.len() != 1 {
                return data_error(
                    "A value-type object must have exactly one key (`list`, `dict`, `struct`, `table`, \
                     `table_input_stream`, `table_output_stream`, or `one_of`)",
                );
            }
            // `map.len() == 1` was just checked above, so this is guaranteed to exist.
            let (key, value) = map.iter().next().unwrap();
            match key.as_str() {
                "list" => Ok(ValueType::list(value_type_from_json(value)?)),
                "dict" => {
                    let arr = match value.as_array() {
                        Some(a) => a,
                        None => {
                            return data_error(
                                "A `dict` value-type must be a two-element array of \
                                 [key-type, value-type]",
                            );
                        }
                    };
                    if arr.len() != 2 {
                        return data_error(
                            "A `dict` value-type must be a two-element array of \
                             [key-type, value-type]",
                        );
                    }
                    Ok(ValueType::dict(value_type_from_json(&arr[0])?, value_type_from_json(&arr[1])?))
                }
                "struct" => {
                    let obj = match value.as_object() {
                        Some(o) => o,
                        None => {
                            return data_error(
                                "A `struct` value-type must be an object with `fields`",
                            );
                        }
                    };
                    // A misspelled key would otherwise silently make the struct type
                    // require nothing at all.
                    if let Some(key) = obj.keys().find(|k| *k != "fields") {
                        return data_error(format!(
                            "Unknown key `{}` in a `struct` value-type: expected only `fields`",
                            key
                        ));
                    }
                    let fields = match obj.get("fields") {
                        Some(f) => columns_from_json(f)?,
                        None => Vec::new(),
                    };
                    Ok(ValueType::Struct(std::sync::Arc::new(types::StructType { fields })))
                }
                "table" => Ok(ValueType::Table(columns_from_json(value)?.into())),
                "table_input_stream" => {
                    Ok(ValueType::TableInputStream(columns_from_json(value)?.into()))
                }
                "table_output_stream" => {
                    Ok(ValueType::TableOutputStream(columns_from_json(value)?.into()))
                }
                "one_of" => {
                    let arr = match value.as_array() {
                        Some(a) => a,
                        None => {
                            return data_error("A `one_of` value-type must be an array of types");
                        }
                    };
                    let types = arr
                        .iter()
                        .map(value_type_from_json)
                        .collect::<CrushResult<Vec<_>>>()?;
                    // Constructed directly as the `OneOf` variant (rather than via the
                    // `ValueType::one_of` smart constructor, which flattens nested `OneOf`s
                    // and collapses to `Any` if any member is `Any`) so decoding is a faithful
                    // structural inverse of `value_type_to_json` -- this codec's job is to
                    // round-trip exactly what was encoded, not to normalize it.
                    Ok(ValueType::OneOf(Cow::Owned(types)))
                }
                other => data_error(format!(
                    "Unknown value-type shape `{}` in native command signature",
                    other
                )),
            }
        }
        _ => data_error(
            "A value-type expression in a native command signature must be a bare string or a \
             single-key object",
        ),
    }
}

fn columns_from_json(v: &Json) -> CrushResult<Vec<ColumnType>> {
    let arr = match v.as_array() {
        Some(a) => a,
        None => return data_error("A table-shaped value-type must be an array of columns"),
    };
    arr.iter().map(column_type_from_json).collect()
}

fn column_type_from_json(v: &Json) -> CrushResult<ColumnType> {
    let obj = match v.as_object() {
        Some(o) => o,
        None => {
            return data_error("A column must be a JSON object with `name` and `type` fields");
        }
    };
    let name = match obj.get("name").and_then(Json::as_str) {
        Some(n) => n.to_string(),
        None => return data_error("A column object requires a string `name` field"),
    };
    let cell_type = match obj.get("type") {
        Some(t) => value_type_from_json(t)?,
        None => return data_error("A column object requires a `type` field"),
    };
    let description = obj
        .get("description")
        .and_then(Json::as_str)
        .unwrap_or("")
        .to_string();
    Ok(ColumnType::new_from_string(name, cell_type, description))
}

/// Everything a native command's `.signature` file describes about itself, parsed from its
/// JSON by `parse_signature`. Mirrors exactly what a `#[signature(...)]`-annotated builtin's
/// own macro-generated metadata carries (see this module's own doc comment).
pub struct NativeSignature {
    pub short_help: String,
    pub long_help: Vec<String>,
    pub output: OutputType,
    pub examples: Vec<String>,
    pub parameters: Vec<Parameter>,
    /// File name (no path separators) of a helper binary, in the same directory as the
    /// command's own executable, that answers dynamic-output/completion requests.
    pub helper: Option<String>,
    /// Whether the helper computes this command's output type per invocation.
    pub dynamic_output: bool,
    /// Whether the helper supplies tab-completion for this command.
    pub custom_completion: bool,
}

/// Parses a native command's `.signature` file content (see this module's own doc comment,
/// and `docs/superpowers/specs/2026-11-22-native-commands-design.md`, "The signature file")
/// into a `NativeSignature`. Never panics on malformed input -- `json_text` ultimately comes
/// from an on-disk file a native command's author controls, not from trusted crush source, so
/// every failure mode (invalid JSON, a missing required field, an unparseable `default`
/// literal, ...) is a `CrushResult::Err`.
pub fn parse_signature(json_text: &str) -> CrushResult<NativeSignature> {
    let parsed: Json = match serde_json::from_str(json_text) {
        Ok(v) => v,
        Err(e) => return data_error(format!("Malformed native command signature: {}", e)),
    };
    let obj = match parsed.as_object() {
        Some(o) => o,
        None => return data_error("A native command signature must be a JSON object"),
    };
    let short_help = match obj.get("short_help").and_then(Json::as_str) {
        Some(s) => s.to_string(),
        None => {
            return data_error(
                "A native command signature requires a string `short_help` field",
            );
        }
    };
    let long_help = match obj.get("long_help") {
        Some(v) => strings_from_json_array(v, "long_help")?,
        None => Vec::new(),
    };
    let output = match obj.get("output") {
        Some(v) => output_type_from_json(v)?,
        None => OutputType::Unknown,
    };
    let examples = match obj.get("examples") {
        Some(v) => strings_from_json_array(v, "examples")?,
        None => Vec::new(),
    };
    let parameters = match obj.get("parameters") {
        Some(v) => {
            let arr = match v.as_array() {
                Some(a) => a,
                None => return data_error("The `parameters` field must be an array"),
            };
            arr.iter()
                .map(parameter_from_json)
                .collect::<CrushResult<Vec<_>>>()?
        }
        None => return data_error("A native command signature requires a `parameters` field"),
    };
    let helper = match obj.get("helper") {
        None => None,
        Some(v) => match v.as_str() {
            Some(h) if h.is_empty() || h == "." || h == ".." || h.contains(['/', '\\']) => {
                return data_error(
                    "The `helper` field must be a plain file name, without path separators",
                );
            }
            Some(h) => Some(h.to_string()),
            None => return data_error("The `helper` field must be a string"),
        },
    };
    let dynamic_output = bool_flag(obj, "dynamic_output")?;
    let custom_completion = bool_flag(obj, "custom_completion")?;
    if helper.is_some() && !dynamic_output && !custom_completion {
        return data_error(
            "A `helper` requires at least one of `dynamic_output` or `custom_completion`",
        );
    }
    if helper.is_none() && (dynamic_output || custom_completion) {
        return data_error(
            "`dynamic_output` and `custom_completion` require a `helper` to be declared",
        );
    }
    Ok(NativeSignature {
        short_help,
        long_help,
        output,
        examples,
        parameters,
        helper,
        dynamic_output,
        custom_completion,
    })
}

fn bool_flag(obj: &serde_json::Map<String, Json>, field: &str) -> CrushResult<bool> {
    match obj.get(field) {
        None => Ok(false),
        Some(v) => match v.as_bool() {
            Some(b) => Ok(b),
            None => data_error(format!("The `{}` field must be a boolean", field)),
        },
    }
}

fn strings_from_json_array(v: &Json, field: &str) -> CrushResult<Vec<String>> {
    let arr = match v.as_array() {
        Some(a) => a,
        None => return data_error(format!("The `{}` field must be an array of strings", field)),
    };
    arr.iter()
        .map(|item| match item.as_str() {
            Some(s) => Ok(s.to_string()),
            None => data_error(format!("The `{}` field must be an array of strings", field)),
        })
        .collect()
}

fn output_type_from_json(v: &Json) -> CrushResult<OutputType> {
    let obj = match v.as_object() {
        Some(o) => o,
        None => return data_error("The `output` field must be a JSON object"),
    };
    let kind = match obj.get("kind").and_then(Json::as_str) {
        Some(k) => k,
        None => return data_error("The `output` field requires a string `kind` field"),
    };
    match kind {
        "unknown" => Ok(OutputType::Unknown),
        "passthrough" => Ok(OutputType::Passthrough),
        "known" => {
            let t = match obj.get("type") {
                Some(t) => t,
                None => return data_error("An `output` of kind `known` requires a `type` field"),
            };
            Ok(OutputType::Known(value_type_from_json(t)?))
        }
        other => data_error(format!(
            "Unknown output kind `{}` in native command signature",
            other
        )),
    }
}

fn parameter_from_json(v: &Json) -> CrushResult<Parameter> {
    let obj = match v.as_object() {
        Some(o) => o,
        None => return data_error("A parameter must be a JSON object"),
    };
    let name = match obj.get("name").and_then(Json::as_str) {
        Some(n) => n.to_string(),
        None => return data_error("A parameter object requires a string `name` field"),
    };
    let value_type = match obj.get("type") {
        Some(t) => value_type_from_json(t)?,
        None => return data_error(format!("Parameter `{}` requires a `type` field", name)),
    };
    let description = obj
        .get("description")
        .and_then(Json::as_str)
        .map(|s| AnyStr::from(s.to_string()));
    let default = match obj.get("default") {
        Some(d) => Some(value_literal_from_json(&value_type, d)?),
        None => None,
    };
    let allowed = match obj.get("allowed") {
        Some(a) => {
            let arr = match a.as_array() {
                Some(arr) => arr,
                None => {
                    return data_error(format!(
                        "Parameter `{}`'s `allowed` field must be an array",
                        name
                    ));
                }
            };
            Some(
                arr.iter()
                    .map(|item| value_literal_from_json(&value_type, item))
                    .collect::<CrushResult<Vec<_>>>()?,
            )
        }
        None => None,
    };
    let named = obj.get("named").and_then(Json::as_bool).unwrap_or(false);
    let unnamed = obj.get("unnamed").and_then(Json::as_bool).unwrap_or(false);
    let dirs_only = obj
        .get("dirs_only")
        .and_then(Json::as_bool)
        .unwrap_or(false);
    Ok(Parameter {
        name: AnyStr::from(name),
        value_type,
        default,
        allowed,
        description,
        complete: None,
        named,
        unnamed,
        dirs_only,
        file_completion: false,
        executable: false,
        annotated: false,
    })
}

/// Decodes one `default`/`allowed` value literal for a parameter declared as `value_type`.
/// Plain JSON scalars map directly to the matching crush scalar `Value`; a JSON *string*
/// for a `glob`/`regex`/`duration`-typed parameter instead goes through that type's
/// own existing literal-parsing (see this module's own doc comment) -- the same code
/// `Node::compile` itself uses for an unquoted literal of that type in ordinary script
/// syntax, rather than a second, parallel parser. `time` has no such literal syntax to reuse
/// (see this module's own doc comment), so it is always rejected here.
fn value_literal_from_json(value_type: &ValueType, v: &Json) -> CrushResult<Value> {
    if let Json::String(s) = v {
        match value_type {
            ValueType::Glob => {
                return Ok(Value::Glob(Glob::new(&crate::util::glob::unescape_glob_literal(s)?).into()));
            }
            ValueType::Regex => {
                return crate::util::regex::regex_value(s);
            }
            ValueType::Duration => return Ok(Value::Duration(Node::parse_duration_literal(s)?)),
            ValueType::Time => {
                return data_error(
                    "A `time`-typed `default`/`allowed` value isn't supported: crush has no \
                     literal syntax for a time value to parse one from (unlike duration/glob/\
                     regex)",
                );
            }
            _ => {}
        }
    }
    match v {
        Json::Null => Ok(Value::Empty),
        Json::String(s) => Ok(Value::from(s.clone())),
        Json::Bool(b) => Ok(Value::from(*b)),
        Json::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Value::from(i as i128))
            } else if let Some(f) = n.as_f64() {
                Ok(Value::from(f))
            } else {
                data_error("Invalid number literal in native command signature")
            }
        }
        _ => data_error(
            "A parameter's `default`/`allowed` value must be a JSON string, number, boolean \
             or null",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;

    fn helper_sig(extra: &str) -> String {
        format!(r#"{{"short_help":"x","parameters":[]{}}}"#, extra)
    }

    #[test]
    fn helper_keys_are_parsed() {
        let s = parse_signature(&helper_sig(
            r#","helper":"dns.helper","dynamic_output":true,"custom_completion":true"#,
        ))
        .unwrap();
        assert_eq!(s.helper.as_deref(), Some("dns.helper"));
        assert!(s.dynamic_output);
        assert!(s.custom_completion);
    }

    #[test]
    fn helper_keys_default_off() {
        let s = parse_signature(&helper_sig("")).unwrap();
        assert_eq!(s.helper, None);
        assert!(!s.dynamic_output);
        assert!(!s.custom_completion);
    }

    #[test]
    fn a_flag_without_a_helper_is_rejected() {
        assert!(parse_signature(&helper_sig(r#","dynamic_output":true"#)).is_err());
        assert!(parse_signature(&helper_sig(r#","custom_completion":true"#)).is_err());
    }

    #[test]
    fn a_helper_without_a_flag_is_rejected() {
        assert!(parse_signature(&helper_sig(r#","helper":"h""#)).is_err());
    }

    #[test]
    fn a_helper_with_a_path_separator_is_rejected() {
        for bad in ["../x", "a/b", "", ".", ".."] {
            let extra = format!(r#","helper":"{}","dynamic_output":true"#, bad);
            assert!(parse_signature(&helper_sig(&extra)).is_err(), "{:?}", bad);
        }
    }

    #[test]
    fn mistyped_helper_keys_are_rejected() {
        assert!(parse_signature(&helper_sig(r#","helper":3,"dynamic_output":true"#)).is_err());
        assert!(
            parse_signature(&helper_sig(r#","helper":"h","dynamic_output":"yes""#)).is_err()
        );
    }

    /// Exact JSON from the design doc's "A full worked example" section
    /// (`docs/superpowers/specs/2026-11-22-native-commands-design.md`).
    const PING_SIGNATURE_JSON: &str = r##"{
  "short_help": "Sends ICMP echo requests to a host.",
  "long_help": [
    "Sends a fixed number of ICMP echo request packets to the given host and",
    "reports round-trip timing. Requires a raw socket, which is why this",
    "command is installed setuid-root rather than requiring crush itself to",
    "run with elevated privilege."
  ],
  "output": {
    "kind": "known",
    "type": {
      "table_input_stream": [
        {"name": "seq", "type": "integer", "description": "the echo request's own sequence number"},
        {"name": "time", "type": "duration", "description": "round-trip time for this reply"}
      ]
    }
  },
  "examples": [
    "# Ping a host 10 times, 500ms apart",
    "$net.ping example.com count=10 interval=500ms"
  ],
  "parameters": [
    {
      "name": "host",
      "type": "string",
      "description": "the hostname or IP address to ping"
    },
    {
      "name": "count",
      "type": "integer",
      "description": "number of echo requests to send",
      "default": 4
    },
    {
      "name": "interval",
      "type": "duration",
      "description": "delay between echo requests",
      "default": "1s"
    }
  ]
}"##;

    #[test]
    fn the_spec_s_own_ping_example_parses() {
        let sig = parse_signature(PING_SIGNATURE_JSON).unwrap();
        assert_eq!(sig.short_help, "Sends ICMP echo requests to a host.");
        assert_eq!(sig.parameters.len(), 3);
        assert_eq!(sig.parameters[0].name.as_ref(), "host");
        assert!(!sig.parameters[0].named && !sig.parameters[0].unnamed);
        assert_eq!(sig.parameters[1].name.as_ref(), "count");
        // `Value` has no `Debug` impl, so `assert_eq!` (which needs one for the failure
        // message) isn't usable here -- a plain `assert!` only needs `PartialEq`.
        assert!(sig.parameters[1].default == Some(Value::from(4i128)));
        assert_eq!(sig.parameters[2].name.as_ref(), "interval");
        // "1s" parsed via crush's own duration-literal lexing, per the spec's
        // "What's left to the builder" note -- not a JSON number.
        assert!(sig.parameters[2].default == Some(Value::from(Duration::seconds(1))));
    }

    #[test]
    fn missing_short_help_is_rejected() {
        assert!(parse_signature(r#"{"parameters": []}"#).is_err());
    }

    #[test]
    fn malformed_json_is_rejected_not_a_panic() {
        assert!(parse_signature("{not valid json").is_err());
    }

    #[test]
    fn an_unparseable_default_literal_is_rejected() {
        let json = r#"{"short_help": "x", "parameters": [
            {"name": "d", "type": "duration", "default": "not-a-duration"}
        ]}"#;
        assert!(parse_signature(json).is_err());
    }

    /// `null` is the one way to give an optional `time` parameter (which has no literal
    /// syntax of its own) a default: `$empty`, meaning "not given".
    #[test]
    fn a_null_default_is_empty() {
        let json = r#"{"short_help": "x", "parameters": [
            {"name": "since", "type": {"one_of": ["time", "empty"]}, "default": null}
        ]}"#;
        let sig = parse_signature(json).unwrap();
        assert!(sig.parameters[0].default == Some(Value::Empty));
        // The empty value has no literal (`$empty` is the empty *type*), so the
        // command's help shows it as `Display` does.
        assert!(sig.parameters[0].to_string().ends_with("= <empty>"), "{}", sig.parameters[0]);
    }

    #[test]
    fn scalar_types_round_trip() {
        for t in [
            ValueType::String,
            ValueType::Integer,
            ValueType::Float,
            ValueType::Bool,
            ValueType::Duration,
            ValueType::Time,
            ValueType::Glob,
            ValueType::Regex,
            ValueType::Binary,
            ValueType::Any,
            ValueType::Empty,
            ValueType::empty_struct(),
        ] {
            let json = value_type_to_json(&t);
            assert_eq!(value_type_from_json(&json).unwrap(), t);
        }
    }

    #[test]
    fn the_removed_file_type_is_rejected() {
        // A path is a string now; a signature still naming `file` is from an older crush.
        let err = value_type_from_json(&Json::String("file".to_string())).unwrap_err();
        assert!(err.message().contains("scripts/install.sh"), "{}", err.message());
    }

    #[test]
    fn list_type_round_trips() {
        let t = ValueType::list(ValueType::String);
        assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
    }

    #[test]
    fn dict_type_round_trips() {
        let t = ValueType::dict(ValueType::String, ValueType::Integer);
        assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
    }

    #[test]
    fn unparametrized_list_and_dict_types_round_trip() {
        for t in [ValueType::List(None), ValueType::Dict(None)] {
            assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
        }
    }

    #[test]
    fn table_input_stream_type_round_trips() {
        let t = ValueType::TableInputStream(vec![ColumnType::new(
            "seq",
            ValueType::Integer,
            "sequence number",
        )].into());
        assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
    }

    #[test]
    fn unsupported_type_is_a_crush_result_err_not_a_panic() {
        let bad = serde_json::json!({"unknown_shape": "x"});
        assert!(value_type_from_json(&bad).is_err());
    }

    #[test]
    fn parametrized_struct_type_round_trips() {
        let t = ValueType::Struct(std::sync::Arc::new(types::StructType {
            fields: vec![
                ColumnType::new("x", ValueType::Float, ""),
                ColumnType::new("p", ValueType::struct_of(&[ColumnType::new("y", ValueType::Integer, "")]), "a point"),
            ],
        }));
        assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
        assert_eq!(value_type_to_json(&ValueType::empty_struct()), serde_json::json!("struct"));
    }

    #[test]
    fn struct_type_with_an_unknown_key_is_rejected() {
        let typo = serde_json::json!({"struct": {"field": [{"name": "x", "type": "integer"}]}});
        assert!(value_type_from_json(&typo).is_err());
        let extra = serde_json::json!({"struct": {"fields": [], "instance": []}});
        assert!(value_type_from_json(&extra).is_err());
        let old = serde_json::json!({"struct": {"fields": [], "instance_fields": []}});
        assert!(value_type_from_json(&old).is_err());
        let ok = serde_json::json!({"struct": {"fields": []}});
        assert!(value_type_from_json(&ok).is_ok());
    }

    #[test]
    fn table_type_round_trips() {
        let t = ValueType::Table(vec![ColumnType::new("name", ValueType::String, "")].into());
        assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
    }

    #[test]
    fn table_output_stream_type_round_trips() {
        let t = ValueType::TableOutputStream(vec![ColumnType::new(
            "ok",
            ValueType::Bool,
            "whether it succeeded",
        )].into());
        assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
    }

    #[test]
    fn one_of_type_round_trips() {
        let t = ValueType::OneOf(Cow::Owned(vec![ValueType::String, ValueType::Integer]));
        assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
    }

    #[test]
    fn column_description_round_trips_through_json() {
        let json = value_type_to_json(&ValueType::TableInputStream(vec![ColumnType::new(
            "seq",
            ValueType::Integer,
            "sequence number",
        )].into()));
        let columns = json
            .get("table_input_stream")
            .and_then(|v| v.as_array())
            .unwrap();
        assert_eq!(columns.len(), 1);
        assert_eq!(
            columns[0].get("description").and_then(Json::as_str),
            Some("sequence number")
        );
    }

    #[test]
    fn unknown_scalar_string_is_an_err() {
        let bad = serde_json::json!("not_a_real_type");
        assert!(value_type_from_json(&bad).is_err());
    }

    #[test]
    fn malformed_dict_shape_is_an_err() {
        let bad = serde_json::json!({"dict": ["string"]});
        assert!(value_type_from_json(&bad).is_err());
    }
}
