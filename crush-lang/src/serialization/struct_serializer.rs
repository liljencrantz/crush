use super::super::errors::{CrushResult, error};
use super::super::value::Value;
use super::model;
use super::model::{Element, element};
use super::{DeferredFill, DeferredWrite, DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::any_str::AnyStr;
use crate::lang::data::r#struct::{Struct, StructKind};
use crate::lang::data::table::ColumnType;
use types::struct_type::StructType;
use crate::util::identity_arc::Identity;

/// Fills in `res`'s own members from struct element `id` -- the half of
/// `Struct::deserialize` that `DeserializationState::fill_or_defer` may postpone
/// until no struct/scope is mid-way through resolving its links.
pub(super) fn fill_struct_members(
    id: usize,
    res: &Struct,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<()> {
    let element::Element::Struct(s) = element_at(id, elements)? else {
        return error("Expected struct");
    };
    for (name, value) in deserialize_members(&s.members, elements, state)? {
        res.set(&name, value);
    }
    let defaults = match &s.kind {
        Some(model::r#struct::Kind::ClassKind(c)) => &c.defaults,
        Some(model::r#struct::Kind::MixinKind(m)) => &m.defaults,
        _ => return Ok(()),
    };
    let defaults = deserialize_members(defaults, elements, state)?;
    res.set_field_defaults(defaults.into_iter().map(|(n, v)| (AnyStr::from(n), v)).collect());
    Ok(())
}

fn deserialize_members(
    ids: &[u64],
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<Vec<(String, Value)>> {
    ids.iter()
        .map(|member_idx| match element_at(*member_idx as usize, elements)? {
            element::Element::Member(smember) => Ok((
                String::deserialize(smember.name as usize, elements, state)?,
                Value::deserialize(smember.value as usize, elements, state)?,
            )),
            _ => error("Expected a member"),
        })
        .collect()
}

fn deserialize_columns(
    ids: &[u64],
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<Vec<ColumnType>> {
    ids.iter()
        .map(|id| ColumnType::deserialize(*id as usize, elements, state))
        .collect()
}

fn serialize_columns(
    columns: &[ColumnType],
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<Vec<u64>> {
    columns
        .iter()
        .map(|c| c.serialize(elements, state).map(|idx| idx as u64))
        .collect()
}

fn deserialize_kind(
    kind: &Option<model::r#struct::Kind>,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<StructKind> {
    Ok(match kind {
        None | Some(model::r#struct::Kind::Data(_)) => StructKind::Data,
        Some(model::r#struct::Kind::ClassKind(c)) => {
            let pattern = c.pattern.clone().unwrap_or_default();
            StructKind::class(
                deserialize_columns(&c.instance_fields, elements, state)?,
                std::sync::Arc::new(StructType {
                    fields: deserialize_columns(&pattern.fields, elements, state)?,
                    instance_fields: deserialize_columns(&pattern.instance_fields, elements, state)?,
                }),
            )
        }
        Some(model::r#struct::Kind::MixinKind(m)) => StructKind::Mixin {
            instance_fields: deserialize_columns(&m.instance_fields, elements, state)?,
            requires: deserialize_columns(&m.requires, elements, state)?,
            methods: m.methods.iter().map(|name| AnyStr::from(name.clone())).collect(),
        },
    })
}

fn serialize_kind(
    kind: &StructKind,
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<Option<model::r#struct::Kind>> {
    Ok(match kind {
        StructKind::Data => None,
        StructKind::Class { instance_fields, pattern, .. } => {
            Some(model::r#struct::Kind::ClassKind(model::ClassKind {
                instance_fields: serialize_columns(instance_fields, elements, state)?,
                pattern: Some(model::StructType {
                    fields: serialize_columns(&pattern.fields, elements, state)?,
                    instance_fields: serialize_columns(&pattern.instance_fields, elements, state)?,
                }),
                // Written with the members, see `write_struct_members`.
                defaults: Vec::new(),
            }))
        }
        StructKind::Mixin { instance_fields, requires, methods } => {
            Some(model::r#struct::Kind::MixinKind(model::MixinKind {
                instance_fields: serialize_columns(instance_fields, elements, state)?,
                requires: serialize_columns(requires, elements, state)?,
                methods: methods.iter().map(|name| name.to_string()).collect(),
                // Written with the members, see `write_struct_members`.
                defaults: Vec::new(),
            }))
        }
    })
}

impl Serializable<Struct> for Struct {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Struct> {
        if let Some(s) = state.structs.get(&id) {
            return Ok(s.clone());
        }
        // Taken before this node's link window opens: see `fill_or_defer`.
        let mark = state.deferred_mark();
        // Not itself depth-guarded: reached through `Value::deserialize` (which is),
        // a struct's members are one level deeper than it, not two. Only its own
        // class link, which recurses without going through a `Value`, is guarded.
        match element_at(id, elements)? {
            element::Element::Struct(s) => {
                state.trace_first_visit(id);
                // The kind holds only types, never values, so it can be decoded before
                // the struct exists without any risk of reaching the struct itself.
                let kind = deserialize_kind(&s.kind, elements, state)?;
                let is_data = kind == StructKind::Data;
                let res = Struct::empty_of_kind(kind);
                state.structs.insert(id, res.clone());
                match s.class {
                    None | Some(model::r#struct::Class::HasClass(_)) => {}
                    Some(model::r#struct::Class::ClassValue(class_id)) => {
                        if !is_data {
                            return error("Only a data struct can be an instance of a class");
                        }
                        let class_id = class_id as usize;
                        state.linking.insert(id);
                        let class =
                            state.nested(|state| Struct::deserialize(class_id, elements, state))?;
                        // See `DeserializationState::check_link`.
                        state.check_link(id, class_id)?;
                        state.linking.remove(&id);
                        // A class never has a class itself, so member lookup through
                        // the link is always exactly one step.
                        if !class.is_class() || class.class().is_some() {
                            return error("A struct's class must be a class");
                        }
                        res.link_class(class);
                    }
                }
                state.fill_or_defer(mark, DeferredFill::Struct(id, res.clone()), elements)?;
                Ok(res)
            }
            _ => error("Expected struct"),
        }
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        let id = self.id();
        if let Some(idx) = state.with_id.get(&id) {
            return Ok(*idx);
        }
        // Step for step what `Struct::deserialize` does when reading this element
        // back (see `MAX_SERIALIZATION_DEPTH`): take the mark, cache the node, write
        // the class link -- just the link, any of the class's own members are
        // queued, not written, while this node is linking -- and only then write
        // the members, through the same mark-bounded queue.
        let mark = state.deferred_mark();
        let idx = elements.len();
        elements.push(model::Element::default());
        state.with_id.insert(id, idx);
        state.trace_first_visit(idx);
        let members = self.local_elements();

        let kind = serialize_kind(&self.kind(), elements, state)?;
        let class = match self.class() {
            Some(c) => {
                state.begin_linking(idx);
                let class_idx = state.nested(|state| c.serialize(elements, state))?;
                state.check_link(idx, class_idx)?;
                state.end_linking(idx);
                Some(model::r#struct::Class::ClassValue(class_idx as u64))
            }
            None => None,
        };
        elements[idx] = model::Element {
            element: Some(element::Element::Struct(model::Struct {
                class,
                members: Vec::new(),
                kind,
            })),
        };
        let defaults = self.field_defaults();
        state.write_or_defer(mark, DeferredWrite::Struct { idx, members, defaults }, elements)?;
        Ok(idx)
    }
}

/// Writes the members of the struct whose element is at `idx` -- the half of
/// `Struct::serialize` that `SerializationState::write_or_defer` may postpone,
/// mirroring `fill_struct_members`.
pub(super) fn write_struct_members(
    idx: usize,
    members: Vec<(AnyStr, Value)>,
    defaults: Vec<(AnyStr, Value)>,
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<()> {
    let member_idxs = serialize_members(members, elements, state)?;
    let default_idxs = serialize_members(defaults, elements, state)?;
    match &mut elements[idx].element {
        Some(element::Element::Struct(s)) => {
            s.members = member_idxs;
            match &mut s.kind {
                Some(model::r#struct::Kind::ClassKind(c)) => c.defaults = default_idxs,
                Some(model::r#struct::Kind::MixinKind(m)) => m.defaults = default_idxs,
                _ if default_idxs.is_empty() => {}
                _ => return error("Only a class or a mixin has field defaults"),
            }
        }
        _ => return error("Expected struct"),
    }
    Ok(())
}

fn serialize_members(
    members: Vec<(AnyStr, Value)>,
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<Vec<u64>> {
    let mut idxs = Vec::with_capacity(members.len());
    for (name, value) in members {
        let el = model::Element {
            element: Some(element::Element::Member(model::Member {
                name: name.to_string().serialize(elements, state)? as u64,
                value: value.serialize(elements, state)? as u64,
            })),
        };
        idxs.push(elements.len() as u64);
        elements.push(el);
    }
    Ok(idxs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::serialization::{deserialize_reader_sync, serialize_writer_sync};
    use crate::lang::state::scope::Scope;
    use std::io::Cursor;

    use crate::lang::data::r#struct::StructKind;
    use crate::lang::data::table::ColumnType;
    use crate::lang::value::ValueType;
    use types::struct_type::StructType;

    fn round_trip(value: Value) -> Value {
        let mut buf = Vec::new();
        serialize_writer_sync(value, &mut buf).unwrap();
        deserialize_reader_sync(&mut Cursor::new(buf), &Scope::create_root()).unwrap()
    }

    /// An instance's class carries its shared members (e.g. methods). Serializing must
    /// preserve the class link, the class's kind (with its instance fields and pattern)
    /// and sharing: two instances of one class still share one class afterwards.
    #[test]
    fn class_instance_round_trips_through_pup() {
        let instance_fields = vec![ColumnType::new("name", ValueType::String, "the name.")];
        let pattern = std::sync::Arc::new(StructType::new(vec![
            ColumnType::new("greeting", ValueType::String, "a greeting."),
            ColumnType::new("name", ValueType::String, "the name."),
        ]));
        let class = Struct::new_class(
            vec![("greeting", crate::value_literal!("hello from class"))],
            instance_fields.clone(),
            pattern.clone(),
        );
        let a = Struct::new_instance(vec![("name".into(), crate::value_literal!("a"))], class.clone()).unwrap();
        let b = Struct::new_instance(vec![("name".into(), crate::value_literal!("b"))], class.clone()).unwrap();
        let pair = Struct::new(vec![("a", Value::Struct(a)), ("b", Value::Struct(b))], None);

        let Value::Struct(back) = round_trip(Value::Struct(pair)) else { panic!("expected a struct") };
        let (Some(Value::Struct(a)), Some(Value::Struct(b))) = (back.get("a"), back.get("b")) else {
            panic!("instances lost");
        };
        assert!(a.get("name") == Some(crate::value_literal!("a")));
        assert!(a.get("greeting") == Some(crate::value_literal!("hello from class")));
        assert!(matches!(a.kind(), StructKind::Data));
        let class_a = a.class().expect("class link lost");
        let class_b = b.class().expect("class link lost");
        assert_eq!(class_a.id(), class_b.id(), "the two instances no longer share one class");
        match class_a.kind() {
            StructKind::Class { instance_fields: f, pattern: p, .. } => {
                assert_eq!(f, instance_fields);
                assert!(p == pattern);
            }
            _ => panic!("class kind lost"),
        }
        assert!(class_a.class().is_none());
        // The class's map of declared field types isn't written; it is rebuilt on read.
        assert!(a.declared_field_type("name") == Some(ValueType::String));
        assert!(a.declared_field_type("greeting").is_none());
    }

    #[test]
    fn mixin_round_trips_through_pup() {
        let mixin = Struct::new_mixin_with_defaults(
            vec![("len", Value::Integer(3))],
            vec![ColumnType::new("z", ValueType::Float, "z.")],
            vec![("z".into(), Value::Float(1.5))],
            vec![ColumnType::new("cmp", ValueType::Command, "cmp.")],
            vec!["len".into()],
        );
        let Value::Struct(back) = round_trip(Value::Struct(mixin)) else { panic!("expected a struct") };
        match back.kind() {
            StructKind::Mixin { instance_fields, requires, methods } => {
                assert_eq!(instance_fields[0].name(), "z");
                assert_eq!(requires[0].name(), "cmp");
                assert_eq!(methods, vec![AnyStr::from("len")]);
            }
            _ => panic!("mixin kind lost"),
        }
        assert!(back.get("len") == Some(Value::Integer(3)));
        let defaults = back.field_defaults();
        assert_eq!(defaults.len(), 1);
        assert_eq!(defaults[0].0.as_ref(), "z");
        assert!(defaults[0].1 == Value::Float(1.5));
    }
}
