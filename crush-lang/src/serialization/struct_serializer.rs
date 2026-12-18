use super::super::errors::{CrushResult, data_error, error};
use super::super::value::Value;
use super::model;
use super::model::{Element, element};
use super::{DeferredFill, DeferredWrite, DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::any_str::AnyStr;
use crate::lang::data::r#struct::{Struct, StructKind};
use crate::lang::data::table::ColumnType;
use types::struct_type::StructType;
use crate::util::identity_arc::Identity;
use std::collections::HashSet;
use std::sync::Arc;

/// Fills in the own members of the data struct or instance `res` from struct element
/// `id` -- the half of `Struct::deserialize` that `DeserializationState::fill_or_defer`
/// may postpone. Classes and mixins are never filled in afterwards: they are immutable,
/// so `Struct::deserialize` reads them whole before creating them.
pub(super) fn fill_struct_members(
    id: usize,
    res: &Struct,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<()> {
    let element::Element::Struct(s) = element_at(id, elements)? else {
        return error("Expected struct");
    };
    let members = deserialize_members(&s.members, elements, state)?;
    match res.class() {
        None => {
            for (name, value) in members {
                res.set(&name, value)?;
            }
        }
        // An instance has exactly the fields its class declares.
        Some(class) => {
            let mut given = HashSet::new();
            for (name, value) in members {
                if !given.insert(name.clone()) {
                    return data_error(format!("Corrupt pup value: instance field `{}` given twice", name));
                }
                res.set(&name, value)?;
            }
            if let Some(missing) = class
                .as_class()
                .and_then(|c| c.instance_fields().iter().find(|f| !given.contains(f.name())))
            {
                return data_error(format!(
                    "Corrupt pup value: instance lacks the field `{}`",
                    missing.name()
                ));
            }
        }
    }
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

fn any_str_pairs(pairs: Vec<(String, Value)>) -> Vec<(AnyStr, Value)> {
    pairs.into_iter().map(|(n, v)| (AnyStr::from(n), v)).collect()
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

/// A class or mixin is immutable, so it is read whole -- its kind, then its members and
/// field defaults -- and only then created and cached. The types of its members and
/// defaults are only checked once the whole value is read (see
/// `DeserializationState::validate`): the mutable values they hold may not be filled in
/// yet. While it is being read (`building`),
/// nothing may refer to it: no value can, since it doesn't exist yet. A runtime class can
/// still refer to itself, but only through something mutable (a method's `$self` lives in
/// a scope), and every mutable value's contents -- a data struct's, an instance's, a
/// scope's, a list's or a dict's -- are deferred while any class is being built (see
/// `DeserializationState::fill_or_defer`), so they are only read once the class is
/// cached. The writer runs the same algorithm, and refuses a value that refers to a
/// class being built any other way.
fn deserialize_frozen(
    id: usize,
    s: &model::Struct,
    mark: usize,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<Struct> {
    if let Some(model::r#struct::Class::ClassValue(_)) = s.class {
        return error("Only a data struct can be an instance of a class");
    }
    // The kind holds only types, never values, so it can't reach anything being built.
    let res = match &s.kind {
        Some(model::r#struct::Kind::ClassKind(c)) => {
            let instance_fields = deserialize_columns(&c.instance_fields, elements, state)?;
            let pattern = c.pattern.clone().unwrap_or_default();
            let pattern = Arc::new(StructType::new(deserialize_columns(&pattern.fields, elements, state)?));
            state.building.insert(id);
            let members = deserialize_members(&s.members, elements, state)?;
            let defaults = deserialize_members(&c.defaults, elements, state)?;
            state.building.remove(&id);
            let class = Struct::new_class_unchecked(
                any_str_pairs(members),
                instance_fields,
                any_str_pairs(defaults),
                pattern,
            )?;
            set_name(&class, &c.name)?;
            class
        }
        Some(model::r#struct::Kind::MixinKind(m)) => {
            let instance_fields = deserialize_columns(&m.instance_fields, elements, state)?;
            let requires = deserialize_columns(&m.requires, elements, state)?;
            let pattern = m.pattern.clone().unwrap_or_default();
            let pattern = Arc::new(StructType::new(deserialize_columns(&pattern.fields, elements, state)?));
            state.building.insert(id);
            let members = deserialize_members(&s.members, elements, state)?;
            let defaults = deserialize_members(&m.defaults, elements, state)?;
            state.building.remove(&id);
            let mixin = Struct::new_mixin_unchecked(
                any_str_pairs(members),
                instance_fields,
                any_str_pairs(defaults),
                requires,
                m.methods.iter().map(|name| AnyStr::from(name.clone())).collect(),
                Some(pattern),
            )?;
            set_name(&mixin, &m.name)?;
            mixin
        }
        _ => return error("Expected a class or a mixin"),
    };
    // Its members' and defaults' types are checked once the whole value is read.
    state.typed_structs.push(res.clone());
    state.structs.insert(id, res.clone());
    state.fill_deferred(mark, elements)?;
    Ok(res)
}

/// Names a class or mixin read from pup by the name it was written with, if any. A
/// name is a variable's, so an empty one is corrupt.
fn set_name(frozen: &Struct, name: &Option<String>) -> CrushResult<()> {
    match name {
        None => Ok(()),
        Some(name) if name.is_empty() => error("Corrupt pup value: a class or mixin with an empty name"),
        Some(name) => {
            frozen.propose_name(name.clone());
            Ok(())
        }
    }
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
        if state.building.contains(&id) {
            return data_error(
                "Corrupt pup value: a class or mixin contains itself or one of its own instances",
            );
        }
        // Taken before this node's link window opens: see `fill_or_defer`.
        let mark = state.deferred_mark();
        // Not itself depth-guarded: reached through `Value::deserialize` (which is),
        // a struct's members are one level deeper than it, not two. Only its own
        // class link, which recurses without going through a `Value`, is guarded.
        let element::Element::Struct(s) = element_at(id, elements)? else {
            return error("Expected struct");
        };
        state.trace_first_visit(id);
        if !matches!(s.kind, None | Some(model::r#struct::Kind::Data(_))) {
            return deserialize_frozen(id, s, mark, elements, state);
        }
        let res = match s.class {
            None | Some(model::r#struct::Class::HasClass(_)) => Struct::empty(),
            Some(model::r#struct::Class::ClassValue(class_id)) => {
                // An instance can only be created once its class exists, so until then it
                // is being built: nothing may refer to it, which its class's members (the
                // only values read in the meantime, other than mutable ones, which are
                // deferred) never honestly do.
                let class_id = class_id as usize;
                state.building.insert(id);
                state.linking.insert(id);
                let class = state.nested(|state| Struct::deserialize(class_id, elements, state))?;
                // See `DeserializationState::check_link`.
                state.check_link(id, class_id)?;
                state.linking.remove(&id);
                state.building.remove(&id);
                match Struct::unfilled_instance(&class) {
                    // Its fields' types are checked once the whole value is read.
                    Some(instance) => {
                        state.typed_structs.push(instance.clone());
                        instance
                    }
                    None => return error("A struct's class must be a class"),
                }
            }
        };
        state.structs.insert(id, res.clone());
        state.fill_or_defer(mark, DeferredFill::Struct(id, res.clone()), elements)?;
        Ok(res)
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        let id = self.id();
        if let Some(idx) = state.with_id.get(&id) {
            if state.building.contains(idx) {
                return data_error(
                    "Value has a class or mixin that contains itself or one of its own instances other than through a mutable value (a struct, list, dict or scope), which pup can't serialize",
                );
            }
            return Ok(*idx);
        }
        // Step for step what `Struct::deserialize` does when reading this element
        // back (see `MAX_SERIALIZATION_DEPTH`): take the mark, cache the node, write
        // the class link -- just the link, any of the class's own mutable contents are
        // queued, not written, while this node is linking -- and only then write
        // the members, through the same mark-bounded queue. A class or mixin is
        // written whole instead, with every mutable value it holds queued.
        let mark = state.deferred_mark();
        let idx = elements.len();
        elements.push(model::Element::default());
        state.with_id.insert(id, idx);
        state.trace_first_visit(idx);

        match self.kind() {
            StructKind::Class | StructKind::Mixin => {
                let kind = if let Some(c) = self.as_class() {
                    let instance_fields = serialize_columns(c.instance_fields(), elements, state)?;
                    let pattern = serialize_columns(&c.pattern().fields, elements, state)?;
                    state.building.insert(idx);
                    let members = serialize_members(c.members().iter().cloned().collect(), elements, state)?;
                    let defaults = serialize_members(c.defaults().to_vec(), elements, state)?;
                    state.building.remove(&idx);
                    (
                        members,
                        model::r#struct::Kind::ClassKind(model::ClassKind {
                            instance_fields,
                            pattern: Some(model::StructType { fields: pattern }),
                            defaults,
                            name: c.name().map(|name| name.to_string()),
                        }),
                    )
                } else if let Some(m) = self.as_mixin() {
                    let instance_fields = serialize_columns(m.instance_fields(), elements, state)?;
                    let requires = serialize_columns(m.requires(), elements, state)?;
                    let pattern = serialize_columns(&m.pattern().fields, elements, state)?;
                    state.building.insert(idx);
                    let members = serialize_members(m.members().iter().cloned().collect(), elements, state)?;
                    let defaults = serialize_members(m.defaults().to_vec(), elements, state)?;
                    state.building.remove(&idx);
                    (
                        members,
                        model::r#struct::Kind::MixinKind(model::MixinKind {
                            instance_fields,
                            requires,
                            defaults,
                            methods: m.methods().iter().map(|name| name.to_string()).collect(),
                            name: m.name().map(|name| name.to_string()),
                            pattern: Some(model::StructType { fields: pattern }),
                        }),
                    )
                } else {
                    return error("Expected a class or a mixin");
                };
                elements[idx] = model::Element {
                    element: Some(element::Element::Struct(model::Struct {
                        class: None,
                        members: kind.0,
                        kind: Some(kind.1),
                    })),
                };
                state.write_deferred(mark, elements)?;
            }
            StructKind::Data | StructKind::Instance => {
                let members = self.local_elements();
                let class = match self.class() {
                    Some(c) => {
                        state.building.insert(idx);
                        state.begin_linking(idx);
                        let class_idx = state.nested(|state| c.serialize(elements, state))?;
                        state.check_link(idx, class_idx)?;
                        state.end_linking(idx);
                        state.building.remove(&idx);
                        Some(model::r#struct::Class::ClassValue(class_idx as u64))
                    }
                    None => None,
                };
                elements[idx] = model::Element {
                    element: Some(element::Element::Struct(model::Struct {
                        class,
                        members: Vec::new(),
                        kind: None,
                    })),
                };
                state.write_or_defer(mark, DeferredWrite::Struct { idx, members }, elements)?;
            }
        }
        Ok(idx)
    }
}

/// Writes the members of the data struct or instance whose element is at `idx` -- the
/// half of `Struct::serialize` that `SerializationState::write_or_defer` may postpone,
/// mirroring `fill_struct_members`.
pub(super) fn write_struct_members(
    idx: usize,
    members: Vec<(AnyStr, Value)>,
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<()> {
    let member_idxs = serialize_members(members, elements, state)?;
    match &mut elements[idx].element {
        Some(element::Element::Struct(s)) => s.members = member_idxs,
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
                declared_type: None,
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
        let class = Struct::new_class(
            vec![("greeting", crate::value_literal!("hello from class"))],
            instance_fields.clone(),
        )
        .unwrap();
        let pattern = class.pattern_type();
        let a = Struct::new_instance(vec![("name".into(), crate::value_literal!("a"))], class.clone()).unwrap();
        let b = Struct::new_instance(vec![("name".into(), crate::value_literal!("b"))], class.clone()).unwrap();
        let pair = Struct::new(vec![("a", Value::Struct(a)), ("b", Value::Struct(b))], None);

        let Value::Struct(back) = round_trip(Value::Struct(pair)) else { panic!("expected a struct") };
        let (Some(Value::Struct(a)), Some(Value::Struct(b))) = (back.get("a"), back.get("b")) else {
            panic!("instances lost");
        };
        assert!(a.get("name") == Some(crate::value_literal!("a")));
        assert!(a.get("greeting") == Some(crate::value_literal!("hello from class")));
        assert_eq!(a.kind(), StructKind::Instance);
        let class_a = a.class().expect("class link lost");
        let class_b = b.class().expect("class link lost");
        assert_eq!(class_a.id(), class_b.id(), "the two instances no longer share one class");
        let data = class_a.as_class().expect("class kind lost");
        assert_eq!(data.instance_fields(), &instance_fields[..]);
        assert!(*data.pattern() == pattern);
        // An instance's type is its class's pattern, shared.
        assert!(std::sync::Arc::ptr_eq(&a.struct_type(), data.pattern()));
        assert!(class_a.class().is_none());
        // The class's map of field positions isn't written; it is rebuilt on read.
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
        )
        .unwrap();
        let Value::Struct(back) = round_trip(Value::Struct(mixin)) else { panic!("expected a struct") };
        let data = back.as_mixin().expect("mixin kind lost");
        assert_eq!(data.instance_fields()[0].name(), "z");
        assert_eq!(data.requires()[0].name(), "cmp");
        assert_eq!(data.methods(), &[AnyStr::from("len")][..]);
        assert!(back.get("len") == Some(Value::Integer(3)));
        let defaults = back.field_defaults();
        assert_eq!(defaults.len(), 1);
        assert_eq!(defaults[0].0.as_ref(), "z");
        assert!(defaults[0].1 == Value::Float(1.5));
    }

    fn class_with(members: Vec<(&'static str, Value)>, fields: Vec<ColumnType>) -> Struct {
        Struct::new_class(members, fields).unwrap()
    }

    /// A class refers back to itself the way every class with methods does: a member's
    /// scope (a method's defining scope) holds `$self`. The class is read whole before
    /// it exists, so the scope's contents wait until it does, and find it.
    #[test]
    fn class_referring_to_itself_through_a_scope_round_trips() {
        let env = Scope::create_root().create_child(&Scope::create_root(), crate::lang::state::scope::ScopeType::Block);
        let class = class_with(vec![("env", Value::Scope(env.clone()))], vec![]);
        env.declare("self", Value::Struct(class.clone())).unwrap();
        let Value::Struct(back) = round_trip(Value::Struct(class)) else { panic!("expected a struct") };
        let Some(Value::Scope(env)) = back.get("env") else { panic!("scope lost") };
        let Ok(Some(Value::Struct(me))) = env.get("self") else { panic!("$self lost") };
        assert_eq!(me.id(), back.id());
    }

    /// A class-level registry: a list member of a class, holding instances of the class.
    /// Reading the instance reads its class whole, whose list waits until the class --
    /// and then the instance -- exists.
    #[test]
    fn instances_in_a_list_held_by_their_class_round_trip() {
        let registry = std::sync::Arc::new(crate::lang::data::list::List::new(ValueType::Any, []));
        let class = class_with(
            vec![("instances", Value::List(registry.clone()))],
            vec![ColumnType::new("n", ValueType::Integer, "n.")],
        );
        let a = Struct::new(vec![("n", Value::Integer(1))], Some(class.clone()));
        let b = Struct::new(vec![("n", Value::Integer(2))], Some(class.clone()));
        registry.append(&mut vec![Value::Struct(a.clone()), Value::Struct(b)]).unwrap();
        for root in [Value::Struct(a), Value::Struct(class)] {
            let Value::Struct(back) = round_trip(root) else { panic!("expected a struct") };
            let class = back.class().unwrap_or(back.clone());
            let Some(Value::List(l)) = class.get("instances") else { panic!("registry lost") };
            assert_eq!(l.len(), 2);
            for (i, v) in l.iter().enumerate() {
                let Value::Struct(inst) = v else { panic!("instance lost") };
                assert!(inst.get("n") == Some(Value::Integer(i as i128 + 1)));
                assert_eq!(inst.class().unwrap().id(), class.id());
            }
            if back.kind() == StructKind::Instance {
                assert_eq!(l.get(0).ok().map(|v| matches!(v, Value::Struct(s) if s.id() == back.id())), Some(true));
            }
        }
    }
}
