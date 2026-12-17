use crate::lang::errors::{CrushResult, error};
use crate::lang::serialization::model;
use crate::lang::serialization::model::{Element, element};
use crate::lang::serialization::{DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::value::ValueType;
use model::r#type::SimpleTypeKind;
use model::r#type::Type::SimpleType;

/// `ValueType::deserialize`, also returning the size (node count) of the type
/// it built. Memoized by element id: type elements are referenced by index, so
/// a handful of bytes can describe a DAG whose levels each refer to the previous
/// one twice -- and since a `ValueType` is an owned tree, deserializing that
/// unshares every reference, 2^depth nodes. The memo makes the work linear in the
/// number of elements; the node budget (`DeserializationState::charge_type_nodes`,
/// charged for every node actually built or cloned out of the memo) bounds the
/// memory the resulting trees may take.
pub(super) fn deserialize_value_type_sized(
    id: usize,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<(ValueType, usize)> {
    if let Some((t, size)) = state.types.get(&id).cloned() {
        state.charge_type_nodes(size)?;
        return Ok((t, size));
    }
    state.charge_type_nodes(1)?;
    let mut size = 1usize;
    let t = state.nested(|state| {
        if let element::Element::Type(outer_type) = element_at(id, elements)? {
            match outer_type.r#type.as_ref().ok_or("Missing type")? {
                SimpleType(simple_type) => Ok(match simple_type {
                    0 => ValueType::String,
                    1 => ValueType::Integer,
                    2 => ValueType::File,
                    3 => ValueType::Float,
                    4 => ValueType::Command,
                    5 => ValueType::Binary,
                    6 => ValueType::Duration,
                    8 => ValueType::Glob,
                    9 => ValueType::Regex,
                    10 => ValueType::Scope,
                    11 => ValueType::Bool,
                    12 => ValueType::Empty,
                    13 => ValueType::Type,
                    14 => ValueType::Time,
                    16 => ValueType::Any,
                    17 => ValueType::BinaryInputStream,
                    _ => return error("Unrecognised type"),
                }),
                model::r#type::Type::ListType(l) => Ok(ValueType::List(Box::from(
                    deserialize_value_type_sized_into(&mut size, l.element_type as usize, elements, state)?,
                ))),
                model::r#type::Type::DictType(d) => Ok(ValueType::Dict(
                    Box::from(deserialize_value_type_sized_into(&mut size,
                        d.key_type as usize,
                        elements,
                        state,
                    )?),
                    Box::from(deserialize_value_type_sized_into(&mut size,
                        d.value_type as usize,
                        elements,
                        state,
                    )?),
                )),
                model::r#type::Type::TableType(tt) => Ok(ValueType::Table(
                    tt.column_types
                        .iter()
                        .map(|t| super::table_serializer::deserialize_column_type_sized_into(&mut size, *t as usize, elements, state))
                        .collect::<CrushResult<Vec<_>>>()?,
                )),
                model::r#type::Type::StructType(st) => {
                    let mut columns = |ids: &[u64]| {
                        ids.iter()
                            .map(|t| super::table_serializer::deserialize_column_type_sized_into(&mut size, *t as usize, elements, state))
                            .collect::<CrushResult<Vec<_>>>()
                    };
                    let fields = columns(&st.fields)?;
                    let instance_fields = columns(&st.instance_fields)?;
                    // A struct type keeps its fields behind `Arc`s, so every later copy
                    // of it (out of the memo) costs one node, not its whole tree: its
                    // fields were charged once, just now, when they were built.
                    size = 1;
                    Ok(ValueType::Struct(types::StructType {
                        fields: fields.into(),
                        instance_fields: instance_fields.into(),
                    }))
                }
                model::r#type::Type::TableInputStreamType(tt) => Ok(ValueType::TableInputStream(
                    tt.column_types
                        .iter()
                        .map(|t| super::table_serializer::deserialize_column_type_sized_into(&mut size, *t as usize, elements, state))
                        .collect::<CrushResult<Vec<_>>>()?,
                )),
                model::r#type::Type::TableOutputStreamType(tt) => Ok(ValueType::TableOutputStream(
                    tt.column_types
                        .iter()
                        .map(|t| super::table_serializer::deserialize_column_type_sized_into(&mut size, *t as usize, elements, state))
                        .collect::<CrushResult<Vec<_>>>()?,
                )),
                model::r#type::Type::OneOf(of) => Ok(ValueType::OneOf(std::borrow::Cow::Owned(
                    of.types
                        .iter()
                        .map(|t| deserialize_value_type_sized_into(&mut size, *t as usize, elements, state))
                        .collect::<CrushResult<Vec<_>>>()?,
                ))),
            }
        } else {
            error("Invalid type")
        }
    })?;
    state.types.insert(id, (t.clone(), size));
    Ok((t, size))
}

fn deserialize_value_type_sized_into(
    size: &mut usize,
    id: usize,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<ValueType> {
    let (t, s) = deserialize_value_type_sized(id, elements, state)?;
    *size = size.saturating_add(s);
    Ok(t)
}

impl Serializable<ValueType> for ValueType {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<ValueType> {
        Ok(deserialize_value_type_sized(id, elements, state)?.0)
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        state.nested(|state| serialize_value_type_unguarded(self, elements, state))
    }
}

fn serialize_value_type_unguarded(
    this: &ValueType,
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<usize> {
    let tt = match this {
        ValueType::String => SimpleTypeKind::String,
        ValueType::Integer => SimpleTypeKind::Integer,
        ValueType::Time => SimpleTypeKind::Time,
        ValueType::Duration => SimpleTypeKind::Duration,
        ValueType::Glob => SimpleTypeKind::Glob,
        ValueType::Regex => SimpleTypeKind::Regex,
        ValueType::Command => SimpleTypeKind::Command,
        ValueType::File => SimpleTypeKind::File,
        ValueType::Struct(st) => {
            // Struct types that share members share their field lists (`Arc`s), and a
            // shared list is written once: writing the type as a tree would repeat it
            // once per path, exponentially many for structs nested in shared levels.
            // The reader already memoizes type elements by id, so it reads the shared
            // element back as one shared type.
            let key = (
                std::sync::Arc::as_ptr(&st.fields) as usize,
                std::sync::Arc::as_ptr(&st.instance_fields) as usize,
            );
            if let Some((_, idx)) = state.struct_types.get(&key) {
                return Ok(*idx);
            }
            let d = model::StructType {
                fields: st
                    .fields
                    .iter()
                    .map(|t| t.serialize(elements, state).map(|c| c as u64))
                    .collect::<CrushResult<Vec<_>>>()?,
                instance_fields: st
                    .instance_fields
                    .iter()
                    .map(|t| t.serialize(elements, state).map(|c| c as u64))
                    .collect::<CrushResult<Vec<_>>>()?,
            };
            let idx = elements.len();
            elements.push(model::Element {
                element: Some(element::Element::Type(model::Type {
                    r#type: Some(model::r#type::Type::StructType(d)),
                })),
            });
            state.struct_types.insert(key, (st.clone(), idx));
            return Ok(idx);
        }
        ValueType::Scope => SimpleTypeKind::Scope,
        ValueType::Bool => SimpleTypeKind::Bool,
        ValueType::Float => SimpleTypeKind::Float,
        ValueType::Empty => SimpleTypeKind::Empty,
        ValueType::Any => SimpleTypeKind::Any,
        ValueType::Binary => SimpleTypeKind::Binary,
        ValueType::Type => SimpleTypeKind::Type,
        ValueType::List(t) => {
            let l = model::ListType {
                element_type: t.serialize(elements, state)? as u64,
            };
            let idx = elements.len();
            elements.push(model::Element {
                element: Some(element::Element::Type(model::Type {
                    r#type: Some(model::r#type::Type::ListType(l)),
                })),
            });
            return Ok(idx);
        }
        ValueType::OneOf(types) => {
            let l = model::OneOf {
                types: types
                    .iter()
                    .map(|t| t.serialize(elements, state).map(|idx| idx as u64))
                    .collect::<CrushResult<Vec<_>>>()?,
            };
            let idx = elements.len();
            elements.push(model::Element {
                element: Some(element::Element::Type(model::Type {
                    r#type: Some(model::r#type::Type::OneOf(l)),
                })),
            });
            return Ok(idx);
        }
        ValueType::Dict(t1, t2) => {
            let d = model::DictType {
                key_type: t1.serialize(elements, state)? as u64,
                value_type: t2.serialize(elements, state)? as u64,
            };
            let idx = elements.len();
            elements.push(model::Element {
                element: Some(element::Element::Type(model::Type {
                    r#type: Some(model::r#type::Type::DictType(d)),
                })),
            });
            return Ok(idx);
        }
        ValueType::TableOutputStream(col)
        | ValueType::Table(col)
        | ValueType::TableInputStream(col) => {
            let d = model::TableType {
                column_types: col
                    .iter()
                    .map(|t| t.serialize(elements, state).map(|c| c as u64))
                    .collect::<CrushResult<Vec<_>>>()?,
            };
            let idx = elements.len();
            let el = match this {
                ValueType::TableOutputStream(_) => {
                    Some(model::r#type::Type::TableOutputStreamType(d))
                }
                ValueType::Table(_) => Some(model::r#type::Type::TableType(d)),
                ValueType::TableInputStream(_) => {
                    Some(model::r#type::Type::TableInputStreamType(d))
                }
                _ => panic!("Unpossible!"),
            };
            elements.push(model::Element {
                element: Some(element::Element::Type(model::Type { r#type: el })),
            });
            return Ok(idx);
        }
        ValueType::BinaryInputStream => SimpleTypeKind::BinaryStream,
    };

    let idx = elements.len();
    elements.push(model::Element {
        element: Some(element::Element::Type(model::Type {
            r#type: Some(SimpleType(tt as i32)),
        })),
    });
    Ok(idx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::data::table::ColumnType;
    use crate::lang::serialization::{deserialize_reader_sync, serialize_writer_sync};
    use crate::lang::state::scope::Scope;
    use crate::lang::value::Value;
    use std::io::Cursor;

    fn round_trip(t: &ValueType) -> CrushResult<ValueType> {
        let mut buf = Vec::new();
        serialize_writer_sync(Value::Type(std::sync::Arc::new(t.clone())), &mut buf)?;
        match deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root())? {
            Value::Type(t) => Ok((*t).clone()),
            other => panic!("expected a type, got {}", other.value_type()),
        }
    }

    #[test]
    fn struct_type_round_trips() {
        let t = ValueType::Struct(types::StructType {
            fields: std::sync::Arc::new(vec![
                ColumnType::new("x", ValueType::Float, ""),
                ColumnType::new("p", ValueType::struct_of(&[ColumnType::new("y", ValueType::Integer, "")]), ""),
            ]),
            instance_fields: std::sync::Arc::new(vec![ColumnType::new("z", ValueType::String, "")]),
        });
        let back = round_trip(&t).unwrap();
        assert_eq!(back, t);
        // Equality ignores order, so also check the order survived.
        match back {
            ValueType::Struct(s) => {
                assert_eq!(s.fields[0].name(), "x");
                assert_eq!(s.fields[1].name(), "p");
                assert_eq!(s.instance_fields[0].name(), "z");
            }
            _ => panic!("not a struct"),
        }
        assert_eq!(round_trip(&ValueType::empty_struct()).unwrap(), ValueType::empty_struct());
    }

    #[test]
    fn simple_type_15_is_rejected() {
        let elements = vec![Element {
            element: Some(element::Element::Type(model::Type {
                r#type: Some(SimpleType(15)),
            })),
        }];
        let mut state = crate::lang::serialization::new_deserialization_state(&Scope::create_root(), 1);
        assert!(deserialize_value_type_sized(0, &elements, &mut state).is_err());
    }
}
