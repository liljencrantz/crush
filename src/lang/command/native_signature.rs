//! JSON codec for `ValueType`, used by a native command's `.signature` file (see
//! `docs/superpowers/specs/2026-11-22-native-commands-design.md`, "The signature file").
//!
//! `ValueType` has a `Display` impl (`types/src/value_type.rs`) but no corresponding
//! `FromStr`, and there is no standalone, non-evaluating value-type grammar anywhere else in
//! crush -- a type annotation in ordinary script syntax only ever resolves to a `ValueType`
//! by actually running `list`/`dict`/`table_input_stream`/etc. as real commands through the
//! full interpreter. This module is that grammar, scoped exactly to what the design spec's
//! "The signature file" section defines:
//!
//! - Every scalar `ValueType` (`string`, `integer`, `float`, `bool`, `duration`, `time`,
//!   `file`, `glob`, `regex`, `binary`, `any`, `empty`) is its own bare JSON string, spelled
//!   the same way `ValueType`'s own `Display` impl spells it. Note this means the regex type
//!   is spelled `"re"`, not `"regex"` -- that's `ValueType::Regex`'s actual `Display`/
//!   `simple_name()` output (and the real name of the builtin type, `$re`), even though the
//!   spec's own prose refers to it informally as "regex".
//! - `{"list": <value-type>}` -- a list of the given element type.
//! - `{"dict": [<key-type>, <value-type>]}`.
//! - `{"table"|"table_input_stream"|"table_output_stream": [<column>...]}`, where each
//!   `<column>` is `{"name": string, "type": <value-type>, "description": string
//!   (optional)}`.
//! - `{"one_of": [<value-type>...]}`, mirroring `ValueType::OneOf`.
//!
//! Anything else (`Type`, `Scope`, `Command`, `Struct`, `BinaryInputStream`, ...) is simply
//! unsupported: `value_type_from_json` returns a `CrushResult::Err` for it, since its input
//! is untrusted file content and must never panic. `value_type_to_json` only needs to handle
//! the variants above -- nothing in this feature ever constructs one of the unsupported
//! variants to encode -- so it reaches for `unreachable!()` on anything else instead.

use crate::lang::data::table::ColumnType;
use crate::lang::errors::{CrushResult, data_error};
use crate::lang::value::ValueType;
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
        ValueType::File => Json::String("file".to_string()),
        ValueType::Glob => Json::String("glob".to_string()),
        ValueType::Regex => Json::String("re".to_string()),
        ValueType::Binary => Json::String("binary".to_string()),
        ValueType::Any => Json::String("any".to_string()),
        ValueType::Empty => Json::String("empty".to_string()),
        ValueType::List(element) => {
            let mut map = serde_json::Map::new();
            map.insert("list".to_string(), value_type_to_json(element));
            Json::Object(map)
        }
        ValueType::Dict(key, value) => {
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
            "file" => Ok(ValueType::File),
            "glob" => Ok(ValueType::Glob),
            "re" => Ok(ValueType::Regex),
            "binary" => Ok(ValueType::Binary),
            "any" => Ok(ValueType::Any),
            "empty" => Ok(ValueType::Empty),
            other => data_error(format!(
                "Unknown value type `{}` in native command signature",
                other
            )),
        },
        Json::Object(map) => {
            if map.len() != 1 {
                return data_error(
                    "A value-type object must have exactly one key (`list`, `dict`, `table`, \
                     `table_input_stream`, `table_output_stream`, or `one_of`)",
                );
            }
            // `map.len() == 1` was just checked above, so this is guaranteed to exist.
            let (key, value) = map.iter().next().unwrap();
            match key.as_str() {
                "list" => Ok(ValueType::List(Box::new(value_type_from_json(value)?))),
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
                    Ok(ValueType::Dict(
                        Box::new(value_type_from_json(&arr[0])?),
                        Box::new(value_type_from_json(&arr[1])?),
                    ))
                }
                "table" => Ok(ValueType::Table(columns_from_json(value)?)),
                "table_input_stream" => Ok(ValueType::TableInputStream(columns_from_json(value)?)),
                "table_output_stream" => {
                    Ok(ValueType::TableOutputStream(columns_from_json(value)?))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_types_round_trip() {
        for t in [
            ValueType::String,
            ValueType::Integer,
            ValueType::Float,
            ValueType::Bool,
            ValueType::Duration,
            ValueType::Time,
            ValueType::File,
            ValueType::Glob,
            ValueType::Regex,
            ValueType::Binary,
            ValueType::Any,
            ValueType::Empty,
        ] {
            let json = value_type_to_json(&t);
            assert_eq!(value_type_from_json(&json).unwrap(), t);
        }
    }

    #[test]
    fn list_type_round_trips() {
        let t = ValueType::List(Box::new(ValueType::String));
        assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
    }

    #[test]
    fn dict_type_round_trips() {
        let t = ValueType::Dict(Box::new(ValueType::String), Box::new(ValueType::Integer));
        assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
    }

    #[test]
    fn table_input_stream_type_round_trips() {
        let t = ValueType::TableInputStream(vec![ColumnType::new(
            "seq",
            ValueType::Integer,
            "sequence number",
        )]);
        assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
    }

    #[test]
    fn unsupported_type_is_a_crush_result_err_not_a_panic() {
        let bad = serde_json::json!({"unknown_shape": "x"});
        assert!(value_type_from_json(&bad).is_err());
    }

    #[test]
    fn table_type_round_trips() {
        let t = ValueType::Table(vec![ColumnType::new("name", ValueType::String, "")]);
        assert_eq!(value_type_from_json(&value_type_to_json(&t)).unwrap(), t);
    }

    #[test]
    fn table_output_stream_type_round_trips() {
        let t = ValueType::TableOutputStream(vec![ColumnType::new(
            "ok",
            ValueType::Bool,
            "whether it succeeded",
        )]);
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
        )]));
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
