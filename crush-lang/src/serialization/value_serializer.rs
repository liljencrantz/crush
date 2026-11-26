use crate::lang::command::CrushCommand;
use crate::lang::data::dict::Dict;
use crate::lang::data::list::List;
use crate::lang::data::r#struct::Struct;
use crate::lang::data::table::{ColumnType, ColumnTypeExt, Table};
use crate::lang::errors::{CrushResult, data_error, error};
use crate::lang::serialization::model;
use crate::lang::serialization::model::{Element, element};
use crate::lang::serialization::{DeserializationState, Serializable, SerializationState, element_at, scope_members};
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};
use crate::util::glob::Glob;
use chrono::offset::TimeZone;
use chrono::{Duration, Local};
use regex::Regex;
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
    state.values.insert(value.clone(), idx);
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
                    Ok(Value::Regex(std::sync::Arc::from((v.clone(), Regex::new(v)?))))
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
        if self.value_type().is_hashable() && state.values.contains_key(self) {
            return Ok(state.values[self]);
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
                state.values.insert(self.clone(), idx);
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
                state.scope_members.want_all(s);
                s.serialize(elements, state)
            }
            // A dry run (see `scope_members`) only looks for closures and scope values,
            // and can't look inside a stream for them without consuming it.
            Value::TableInputStream(stream) if state.dry_run => {
                if stream.types().iter().any(|c| scope_members::may_hold_scopes(&c.cell_type)) {
                    state.scope_members.unfiltered = true;
                }
                serialize_simple(&Value::Empty, elements, state)
            }
            Value::BinaryInputStream(_) if state.dry_run => serialize_simple(&Value::Empty, elements, state),
            // A stream nested somewhere inside the value being written (a struct
            // field, a list element, a table cell, a scope variable, ...). The wire
            // format can't represent "this cell is still an open channel", so it is
            // drained right here into the concrete value it stands for and that is
            // written instead -- what `Value::materialize` does to it, but without
            // `materialize`'s copy of every struct/list/dict around it, which would
            // destroy their sharing. A *top-level* stream never gets here: see
            // `serialize_writer`, which streams it frame by frame instead.
            Value::TableInputStream(stream) => {
                let mut rows = Vec::new();
                // Not `while let Ok(..)`: only a disconnection is a clean end of
                // stream, any other error is the producer's own and must surface --
                // see `Value::materialize`.
                loop {
                    match stream.recv() {
                        Ok(row) => rows.push(row),
                        Err(e) if e.is_disconnected() => break,
                        Err(e) => return Err(e),
                    }
                }
                let table = Table::from((ColumnType::materialize(stream.types())?, rows));
                Arc::new(table).serialize(elements, state)
            }
            Value::BinaryInputStream(reader) => {
                let mut reader = reader.as_ref().clone();
                let mut bytes = Vec::new();
                std::io::copy(reader.as_mut(), &mut bytes)?;
                serialize_simple(&Value::from(bytes), elements, state)
            }
            Value::TableOutputStream(_) => error("Can't serialize streams"),
        }
    }
}
