use crate::lang::any_str::AnyStr;
use crate::lang::ast::source::Source;
use crate::lang::errors::{CrushResult, data_error, error, serialization_error};
use crate::lang::serialization::model;
use crate::lang::serialization::model::scope::ReturnValue::ReturnValueValue;
use crate::lang::serialization::model::{Element, element, scope};
use crate::lang::serialization::{DeferredFill, DeferredWrite, DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::state::scope::{Scope, ScopeType};
use crate::lang::value::{Value, ValueType};
use crate::util::identity_arc::Identity;
use element::Element::Member;
use model::scope::Calling::CallingValue;
use model::scope::Description::{DescriptionValue, HasDescription};
use model::scope::Name::{HasName, NameValue};
use model::scope::Parent::ParentValue;

fn deserialize_scope_type(value: i32, source: Option<Source>) -> CrushResult<ScopeType> {
    match (value, source) {
        (0, None) => Ok(ScopeType::Loop),
        (1, Some(source)) => Ok(ScopeType::Command { source, name: None }),
        (2, None) => Ok(ScopeType::Conditional),
        (3, None) => Ok(ScopeType::Namespace),
        (4, None) => Ok(ScopeType::Block),
        _ => serialization_error(format!("Invalid scope type {}", value)),
    }
}

/// Fills in `res`'s own return value and members from scope element `id` -- the
/// half of `Scope::deserialize` that `DeserializationState::fill_or_defer` may
/// postpone until no struct/scope is mid-way through resolving its links.
pub(super) fn fill_scope_members(
    id: usize,
    res: &Scope,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<()> {
    let element::Element::UserScope(s) = element_at(id, elements)? else {
        return error("Expected a scope");
    };
    if let Some(ReturnValueValue(rid)) = s.return_value {
        res.set_return_value(Value::deserialize(rid as usize, elements, state)?);
    }
    for mid in s.members.iter() {
        match element_at(*mid as usize, elements)? {
            Member(m) => {
                let name = String::deserialize(m.name as usize, elements, state)?;
                let value = Value::deserialize(m.value as usize, elements, state)?;
                match m.declared_type {
                    // Written before declared types existed, or the same as the
                    // value's type: the value's type.
                    None => res.redeclare(name, value)?,
                    Some(tid) => {
                        let declared = ValueType::deserialize(tid as usize, elements, state)?;
                        if !declared.is_compatible_with(&value.value_type()) {
                            return serialization_error(format!(
                                "The value of the variable `{}`, of type `{}`, is not of its declared type `{}`",
                                name,
                                value.value_type().brief(),
                                declared.brief()
                            ));
                        }
                        res.redeclare_typed(name, value, declared)?;
                    }
                }
            }
            _ => {
                return error("Invalid scope member");
            }
        }
    }
    Ok(())
}

impl Serializable<Scope> for Scope {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Scope> {
        if let Some(s) = state.scopes.get(&id) {
            return Ok(s.clone());
        }
        // Taken before this node's link window opens: see `fill_or_defer`.
        let mark = state.deferred_mark();
        // Not itself depth-guarded, for the same reason as `Struct::deserialize`:
        // only the links (parent, calling, uses), which recurse without going
        // through a `Value`, are.
        match element_at(id, elements)? {
            element::Element::UserScope(s) => {
                state.trace_first_visit(id);
                let name = match s.name {
                    None | Some(HasName(_)) => None,
                    Some(NameValue(n)) => {
                        Some(String::deserialize(n as usize, elements, state)?)
                    }
                };
                let description = match s.description {
                    None | Some(HasDescription(_)) => None,
                    Some(DescriptionValue(n)) => {
                        Some(String::deserialize(n as usize, elements, state)?)
                    }
                };
                let maybe_source = match s.source.as_ref() {
                    None => return data_error("Missing source"),
                    Some(scope::Source::HasSource(_)) => None,
                    Some(scope::Source::SourceValue(id)) => {
                        Some(Source::deserialize(*id as usize, elements, state)?)
                    }
                };
                let res = Scope::create(
                    name,
                    description.map(AnyStr::from),
                    // long_help isn't part of the pup wire format (see Parameter's
                    // `complete`/`dirs_only` fields for the same pattern) -- a
                    // deserialized scope never carries one.
                    None,
                    deserialize_scope_type(s.scope_type, maybe_source)?,
                    s.is_stopped,
                    s.is_readonly,
                );
                state.scopes.insert(id, res.clone());
                // See `DeserializationState::check_link`: `Scope::get` (through
                // `parent` and `uses`) and `do_break`/`do_return`/... (through
                // `calling`) all recurse along these links unguarded.
                state.linking.insert(id);
                if let Some(ParentValue(pid)) = s.parent {
                    let parent = state.nested(|state| Scope::deserialize(pid as usize, elements, state))?;
                    state.check_link(id, pid as usize)?;
                    res.set_parent(Some(parent));
                }
                if let Some(CallingValue(cid)) = s.calling {
                    let calling = state.nested(|state| Scope::deserialize(cid as usize, elements, state))?;
                    state.check_link(id, cid as usize)?;
                    res.set_calling(Some(calling));
                }
                for uid in &s.uses {
                    let used = state.nested(|state| Scope::deserialize(*uid as usize, elements, state))?;
                    state.check_link(id, *uid as usize)?;
                    res.r#use(&used);
                }
                state.linking.remove(&id);
                state.fill_or_defer(mark, DeferredFill::Scope(id, res.clone()), elements)?;
                Ok(res)
            }
            element::Element::InternalScope(s) => {
                let strings: Vec<String> = Vec::deserialize(*s as usize, elements, state)?;
                let path: Vec<AnyStr> = strings.into_iter().map(AnyStr::from).collect();
                match state.env.get_absolute_path(path) {
                    Ok(Value::Scope(s)) => Ok(s),
                    Ok(_) => error("Value is not a scope"),
                    Err(_) => error("Invalid path for scope lookup"),
                }
            }
            _ => error("Expected a scope"),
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
        // Taken before this node's link window opens, like `Scope::deserialize`'s.
        let mark = state.deferred_mark();
        let idx = elements.len();
        elements.push(model::Element::default());
        state.with_id.insert(id, idx);

        if let Ok(p) = self.full_path() {
            let strings_idx = p.serialize(elements, state)?;
            elements[idx] = Element {
                element: Some(element::Element::InternalScope(strings_idx as u64)),
            };
            return Ok(idx);
        }

        // Step for step what `Scope::deserialize` does when reading this element
        // back (see `MAX_SERIALIZATION_DEPTH`): name and source, then every link
        // (parent, calling, uses, in that order) -- just the links, each link
        // target's own members are queued, not written, while this node is linking
        // -- and only once all of them are written, the return value and members,
        // through the same mark-bounded queue.
        state.trace_first_visit(idx);
        let scope_data = self.export()?;
        // Only the members discovery planned to send, see `capture`.
        let members = state
            .capture
            .members_to_write(id, &scope_data.mapping)?
            .into_iter()
            .map(|(name, value)| {
                let declared = scope_data.declared_types.get(&name).cloned();
                (name, value, declared)
            })
            .collect();
        let mut sscope: model::Scope = model::Scope::default();
        sscope.name = match scope_data.name {
            None => Some(HasName(false)),
            Some(n) => Some(NameValue(n.to_string().serialize(elements, state)? as u64)),
        };
        sscope.source = match &scope_data.scope_type {
            ScopeType::Command { source, .. } => {
                Some(scope::Source::SourceValue(source.serialize(elements, state)? as u64))
            }
            _ => Some(scope::Source::HasSource(false)),
        };
        sscope.is_readonly = scope_data.is_readonly;
        sscope.is_stopped = scope_data.is_stopped;
        sscope.scope_type = scope_data.scope_type.into();

        state.begin_linking(idx);
        sscope.parent = match scope_data.parent_scope {
            None => Some(model::scope::Parent::HasParent(false)),
            Some(p) => {
                let pid = state.nested(|state| p.serialize(elements, state))?;
                state.check_link(idx, pid)?;
                Some(ParentValue(pid as u64))
            }
        };
        sscope.calling = match scope_data.calling_scope {
            None => Some(model::scope::Calling::HasCalling(false)),
            Some(c) => {
                let cid = state.nested(|state| c.serialize(elements, state))?;
                state.check_link(idx, cid)?;
                Some(CallingValue(cid as u64))
            }
        };
        for u in scope_data.uses.iter() {
            let uid = state.nested(|state| u.serialize(elements, state))?;
            state.check_link(idx, uid)?;
            sscope.uses.push(uid as u64);
        }
        state.end_linking(idx);

        elements[idx] = Element {
            element: Some(element::Element::UserScope(sscope)),
        };
        state.write_or_defer(
            mark,
            DeferredWrite::Scope { idx, return_value: scope_data.return_value, members },
            elements,
        )?;
        Ok(idx)
    }
}

/// Writes the return value and members of the scope whose element is at `idx`
/// -- the half of `Scope::serialize` that `SerializationState::write_or_defer`
/// may postpone, mirroring `fill_scope_members`.
pub(super) fn write_scope_members(
    idx: usize,
    return_value: Option<Value>,
    members: Vec<(AnyStr, Value, Option<ValueType>)>,
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<()> {
    let return_value = match return_value {
        None => None,
        Some(v) => Some(ReturnValueValue(v.serialize(elements, state)? as u64)),
    };
    let mut member_idxs = Vec::with_capacity(members.len());
    for (k, v, declared) in members {
        let name_idx = k.to_string().serialize(elements, state)?;
        let value_idx = v.serialize(elements, state)?;
        let declared_type = match declared {
            Some(t) => Some(t.serialize(elements, state)? as u64),
            None => None,
        };
        member_idxs.push(elements.len() as u64);
        elements.push(Element {
            element: Some(Member(model::Member {
                name: name_idx as u64,
                value: value_idx as u64,
                declared_type,
            })),
        });
    }
    match &mut elements[idx].element {
        Some(element::Element::UserScope(s)) => {
            s.return_value = return_value;
            s.members = member_idxs;
        }
        _ => return error("Expected a scope"),
    }
    Ok(())
}
