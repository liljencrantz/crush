use crate::lang::any_str::AnyStr;
use crate::lang::ast::source::Source;
use crate::lang::errors::{CrushResult, data_error, error, serialization_error};
use crate::lang::serialization::model;
use crate::lang::serialization::model::scope::ReturnValue::ReturnValueValue;
use crate::lang::serialization::model::{Element, element, scope};
use crate::lang::serialization::{DeferredFill, DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::state::scope::{Scope, ScopeType};
use crate::lang::value::Value;
use crate::util::identity_arc::Identity;
use element::Element::Member;
use model::scope::Calling::CallingValue;
use model::scope::Description::{DescriptionValue, HasDescription};
use model::scope::Name::{HasName, NameValue};
use model::scope::Parent::ParentValue;
use std::collections::hash_map::Entry;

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
                res.redeclare(
                    String::deserialize(m.name as usize, elements, state)?,
                    Value::deserialize(m.value as usize, elements, state)?,
                )?;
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
        match state.with_id.entry(id) {
            Entry::Occupied(o) => Ok(*o.get()),
            Entry::Vacant(v) => {
                let idx = elements.len();
                elements.push(model::Element::default());
                v.insert(idx);

                match self.full_path() {
                    Ok(p) => {
                        let strings_idx = p.serialize(elements, state)?;
                        elements[idx] = Element {
                            element: Some(element::Element::InternalScope(strings_idx as u64)),
                        };
                    }
                    Err(_) => {
                        let mut sscope: model::Scope = model::Scope::default();
                        let scope_data = self.export()?;

                        sscope.name = match scope_data.name {
                            None => Some(HasName(false)),
                            Some(n) => {
                                Some(NameValue(n.to_string().serialize(elements, state)? as u64))
                            }
                        };
                        // Name, source, links (parent, calling, uses), then return value and
                        // members: the order `Scope::deserialize` reads them in (see
                        // `MAX_SERIALIZATION_DEPTH`).
                        sscope.source = match &scope_data.scope_type {
                            ScopeType::Command { source, .. } => Some(scope::Source::SourceValue(
                                source.serialize(elements, state)? as u64,
                            )),
                            _ => Some(scope::Source::HasSource(false)),
                        };
                        sscope.parent = match scope_data.parent_scope {
                            None => Some(model::scope::Parent::HasParent(false)),
                            Some(p) => Some(ParentValue(state.nested(|state| p.serialize(elements, state))? as u64)),
                        };
                        sscope.calling = match scope_data.calling_scope {
                            None => Some(model::scope::Calling::HasCalling(false)),
                            Some(c) => Some(CallingValue(state.nested(|state| c.serialize(elements, state))? as u64)),
                        };
                        sscope.is_readonly = scope_data.is_readonly;
                        sscope.is_stopped = scope_data.is_stopped;

                        sscope.scope_type = scope_data.scope_type.into();

                        for u in scope_data.uses.iter() {
                            sscope.uses.push(state.nested(|state| u.serialize(elements, state))? as u64);
                        }

                        sscope.return_value = match scope_data.return_value {
                            None => None,
                            Some(v) => Some(ReturnValueValue(v.serialize(elements, state)? as u64)),
                        };

                        for (k, v) in scope_data.mapping.iter() {
                            let name_idx = k.to_string().serialize(elements, state)?;
                            let value_idx = v.serialize(elements, state)?;

                            let entry_idx = elements.len();
                            elements.push(Element {
                                element: Some(Member(model::Member {
                                    name: name_idx as u64,
                                    value: value_idx as u64,
                                })),
                            });

                            sscope.members.push(entry_idx as u64);
                        }

                        elements[idx] = Element {
                            element: Some(element::Element::UserScope(sscope)),
                        };
                    }
                }
                Ok(idx)
            }
        }
    }
}
