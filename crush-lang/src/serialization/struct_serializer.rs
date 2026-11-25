use super::super::errors::{CrushResult, error};
use super::super::value::Value;
use super::model;
use super::model::{Element, element};
use super::{DeferredFill, DeferredWrite, DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::any_str::AnyStr;
use crate::lang::data::r#struct::Struct;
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
    for member_idx in &s.members {
        match element_at(*member_idx as usize, elements)? {
            element::Element::Member(smember) => {
                let name = String::deserialize(smember.name as usize, elements, state)?;
                let value = Value::deserialize(smember.value as usize, elements, state)?;
                res.set(&name, value);
            }
            _ => return error("Expected a member"),
        }
    }
    Ok(())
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
        // parent link, which recurses without going through a `Value`, is guarded.
        match element_at(id, elements)? {
            element::Element::Struct(s) => {
                state.trace_first_visit(id);
                let res = Struct::empty(None);
                state.structs.insert(id, res.clone());
                let parent = match s.parent {
                    None | Some(model::r#struct::Parent::HasParent(_)) => None,
                    Some(model::r#struct::Parent::ParentValue(parent_id)) => {
                        let parent_id = parent_id as usize;
                        state.linking.insert(id);
                        let parent =
                            state.nested(|state| Struct::deserialize(parent_id, elements, state))?;
                        // See `DeserializationState::check_link`: `Struct::get`
                        // and friends recurse up the parent chain unguarded.
                        state.check_link(id, parent_id)?;
                        state.linking.remove(&id);
                        Some(parent)
                    }
                };

                res.set_parent(parent);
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
        // the parent link -- just the link, any of the parent's own members are
        // queued, not written, while this node is linking -- and only then write
        // the members, through the same mark-bounded queue.
        let mark = state.deferred_mark();
        let idx = elements.len();
        elements.push(model::Element::default());
        state.with_id.insert(id, idx);
        state.trace_first_visit(idx);
        let members = self.local_elements();

        let parent = match self.parent() {
            Some(p) => {
                state.begin_linking(idx);
                let parent_idx = state.nested(|state| p.serialize(elements, state))?;
                state.check_link(idx, parent_idx)?;
                state.end_linking(idx);
                Some(model::r#struct::Parent::ParentValue(parent_idx as u64))
            }
            None => None,
        };
        elements[idx] = model::Element {
            element: Some(element::Element::Struct(model::Struct {
                parent,
                members: Vec::new(),
            })),
        };
        state.write_or_defer(mark, DeferredWrite::Struct { idx, members }, elements)?;
        Ok(idx)
    }
}

/// Writes the members of the struct whose element is at `idx` -- the half of
/// `Struct::serialize` that `SerializationState::write_or_defer` may postpone,
/// mirroring `fill_struct_members`.
pub(super) fn write_struct_members(
    idx: usize,
    members: Vec<(AnyStr, Value)>,
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<()> {
    let mut member_idxs = Vec::with_capacity(members.len());
    for (name, value) in members {
        let el = model::Element {
            element: Some(element::Element::Member(model::Member {
                name: name.to_string().serialize(elements, state)? as u64,
                value: value.serialize(elements, state)? as u64,
            })),
        };
        member_idxs.push(elements.len() as u64);
        elements.push(el);
    }
    match &mut elements[idx].element {
        Some(element::Element::Struct(s)) => s.members = member_idxs,
        _ => return error("Expected struct"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::serialization::{deserialize_reader_sync, serialize_writer_sync};
    use crate::lang::state::scope::Scope;
    use std::io::Cursor;

    /// A struct's parent carries its inherited members (e.g. methods declared via
    /// `class()`). serialize() must preserve it so a struct sent through pup (used by
    /// `$pup.to`/`$pup.from`, `sudo`, and `$remote.exec`) still has access to everything it
    /// inherited once deserialized on the other side.
    #[test]
    fn struct_parent_survives_pup_round_trip() {
        let parent = Struct::new(
            vec![("greeting", crate::value_literal!("hello from parent"))],
            None,
        );
        let child = Struct::new(vec![("name", crate::value_literal!("child"))], Some(parent));

        let mut buf = Vec::new();
        serialize_writer_sync(Value::Struct(child), &mut buf).unwrap();

        let env = Scope::create_root();
        let restored = deserialize_reader_sync(&mut Cursor::new(buf), &env).unwrap();

        let restored_struct = match restored {
            Value::Struct(s) => s,
            other => panic!("expected a struct, got {}", other.value_type().to_string()),
        };

        // The child's own field must survive the round trip.
        assert!(
            restored_struct.get("name") == Some(crate::value_literal!("child")),
            "child's own field `name` did not survive the round trip",
        );
        // The field inherited from the parent must also survive.
        assert!(
            restored_struct.get("greeting") == Some(crate::value_literal!("hello from parent")),
            "field `greeting` inherited from the parent did not survive the round trip \
             (the parent link was likely dropped during serialization)",
        );
    }
}
