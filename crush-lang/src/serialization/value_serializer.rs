use crate::lang::serialization::PupValueKey;
use crate::lang::command::CrushCommand;
use crate::lang::data::dict::Dict;
use crate::lang::data::list::List;
use crate::lang::data::r#struct::Struct;
use crate::lang::data::table::Table;
use crate::lang::errors::{CrushResult, data_error, error};
use crate::lang::serialization::model;
use crate::lang::serialization::model::{Element, element};
use crate::lang::serialization::{DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};
use crate::util::glob::Glob;
use chrono::offset::TimeZone;
use chrono::{Duration, Local};
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::sync::Arc;

fn serialize_simple(
    value: &Value,
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<usize> {
    let idx = elements.len();
    state.values.insert(PupValueKey(value.clone()), idx);
    let el = Element {
        element: Some(match value {
            Value::String(s) => element::Element::String(s.to_string()),
            Value::Glob(s) => element::Element::Glob(s.to_string()),
            Value::Regex(s) => element::Element::Regex(s.0.to_string()),
            Value::File(b) => element::Element::File(b.as_os_str().to_os_string().into_vec()),
            Value::Binary(b) => element::Element::Binary(b.to_vec()),
            Value::Float(f) => element::Element::Float(*f),
            Value::Bool(b) => element::Element::Bool(*b),
            Value::Empty => element::Element::Empty(false),
            Value::Time(d) => element::Element::Time(
                d.timestamp_nanos_opt()
                    .ok_or("Failed to get current time")?,
            ),
            _ => return error("Expected simple value"),
        }),
    };
    elements.push(el);
    Ok(idx)
}

impl Serializable<PathBuf> for PathBuf {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<PathBuf> {
        match Value::deserialize(id, elements, state)? {
            Value::File(p) => Ok(p.to_path_buf()),
            _ => error("Expected file"),
        }
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        Value::File(Arc::from(self.as_path())).serialize(elements, state)
    }
}

impl Serializable<Value> for Value {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Value> {
        if let Some(v) = state.values.get(&id) {
            return Ok(v.clone());
        }
        state.nested(|state| {
            let value = match element_at(id, elements)? {
                element::Element::String(s) => Ok(Value::from(s.as_str())),
                element::Element::File(f) => {
                    Ok(Value::from(PathBuf::from(OsStr::from_bytes(&f[..]))))
                }
                element::Element::Float(v) => Ok(Value::Float(*v)),
                element::Element::Binary(v) => Ok(Value::from(v)),
                element::Element::Glob(v) => Ok(Value::Glob(Glob::new(v).into())),
                element::Element::Regex(v) => {
                    Ok(Value::Regex(std::sync::Arc::from((v.clone(), crate::util::regex::new_regex(v)?))))
                }
                element::Element::Bool(v) => Ok(Value::Bool(*v)),
                element::Element::Empty(_) => Ok(Value::Empty),

                element::Element::SmallInteger(_) | element::Element::LargeInteger(_) => {
                    Ok(Value::Integer(i128::deserialize(id, elements, state)?))
                }

                // `try_seconds`/`checked_add`, not `seconds`/`+`: both panic
                // (in release builds too) on a `secs`/`nanos` pair outside
                // `Duration`'s range, and both come straight off the wire.
                element::Element::Duration(d) => Duration::try_seconds(d.secs)
                    .and_then(|s| s.checked_add(&Duration::nanoseconds(d.nanos as i64)))
                    .map(Value::Duration)
                    .ok_or_else(|| {
                        data_error::<()>("Corrupt pup value: duration out of range").unwrap_err()
                    }),

                element::Element::Time(t) => Ok(Value::Time(Local.timestamp_nanos(*t))),
                element::Element::List(_) => {
                    Ok(std::sync::Arc::<List>::deserialize(id, elements, state)?.into())
                }
                element::Element::Type(_) => {
                    Ok(Value::Type(Arc::new(ValueType::deserialize(id, elements, state)?)))
                }
                element::Element::Table(_) => {
                    Ok(Value::Table(std::sync::Arc::<Table>::deserialize(id, elements, state)?))
                }
                element::Element::Struct(_) => {
                    Ok(Value::Struct(Struct::deserialize(id, elements, state)?))
                }

                element::Element::Command(_)
                | element::Element::BoundCommand(_)
                | element::Element::Closure(_) => Ok(Value::Command(
                    <dyn CrushCommand>::deserialize(id, elements, state)?,
                )),

                element::Element::UserScope(_) | element::Element::InternalScope(_) => {
                    Ok(Value::Scope(Scope::deserialize(id, elements, state)?))
                }
                element::Element::Dict(_) => {
                    Ok(std::sync::Arc::<Dict>::deserialize(id, elements, state)?.into())
                }

                element::Element::TrackedString(_)
                | element::Element::Strings(_)
                | element::Element::ColumnType(_)
                | element::Element::Row(_)
                | element::Element::Location(_)
                | element::Element::Source(_)
                | element::Element::Member(_) => error("Not a value"),

                element::Element::StreamRef(r) => {
                    super::stream_mux::deserialize_stream_ref(r, elements, state)
                }
            }?;
            state.values.insert(id, value.clone());
            Ok(value)
        })
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        state.nested(|state| self.serialize_unguarded(elements, state))
    }
}

impl Value {
    fn serialize_unguarded(&self, elements: &mut Vec<Element>, state: &mut SerializationState) -> CrushResult<usize> {
        if self.value_type().is_hashable() {
            if let Some(idx) = state.values.get(&PupValueKey(self.clone())) {
                return Ok(*idx);
            }
        }

        match self {
            Value::String(_)
            | Value::Glob(_)
            | Value::Regex(_)
            | Value::File(_)
            | Value::Binary(_)
            | Value::Float(_)
            | Value::Bool(_)
            | Value::Empty
            | Value::Time(_) => serialize_simple(self, elements, state),

            Value::Integer(s) => s.serialize(elements, state),

            Value::Duration(d) => {
                let mut node = Element::default();
                let mut dd = model::Duration::default();
                dd.secs = d.num_seconds();
                dd.nanos = d.subsec_nanos();
                node.element = Some(element::Element::Duration(dd));
                let idx = elements.len();
                state.values.insert(PupValueKey(self.clone()), idx);
                elements.push(node);
                Ok(idx)
            }

            Value::Type(t) => t.serialize(elements, state),
            Value::List(l) => l.serialize(elements, state),
            Value::Table(t) => t.serialize(elements, state),
            Value::Command(c) => c.serialize(elements, state),
            Value::Struct(s) => s.serialize(elements, state),
            Value::Dict(d) => d.serialize(elements, state),
            Value::Scope(s) => {
                state.capture.check_scope_value(s)?;
                s.serialize(elements, state)
            }
            // A stream nested somewhere inside the value being written (a struct
            // field, a list element, a table cell, ...; never a captured variable,
            // see `capture`). Never drained -- it may never end: written as a
            // placeholder, its data sent after the value, see `stream_mux`. Not
            // read from at all here. (A *top-level* stream never gets here: see
            // `serialize_writer`.)
            Value::TableInputStream(_) | Value::BinaryInputStream(_) => {
                super::stream_mux::serialize_stream_ref(self, elements, state)
            }
            Value::TableOutputStream(_) => error("Can't serialize streams"),
        }
    }
}
