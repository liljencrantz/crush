use super::super::errors::{CrushResult, data_error, error};
use super::super::value::{Value, ValueType};
use super::model;
use super::model::{Element, element};
use super::{DeferredFill, DeferredWrite, DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::data::dict::Dict;
use crate::util::identity_arc::Identity;
use std::sync::Arc;

/// Fills in the entries of `dict` from dict element `id` -- the half of
/// `Dict::deserialize` that `DeserializationState::fill_or_defer` may postpone, as it
/// does a struct's members.
pub(super) fn fill_dict_elements(
    id: usize,
    dict: &Arc<Dict>,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<()> {
    let element::Element::Dict(d) = element_at(id, elements)? else {
        return error("Expected a dict");
    };
    for pair in d.elements[..].chunks(2) {
        dict.insert(
            Value::deserialize(pair[0] as usize, elements, state)?,
            Value::deserialize(pair[1] as usize, elements, state)?,
        )?;
    }
    Ok(())
}

/// Writes the entries of the dict whose element is at `idx`, mirroring
/// `fill_dict_elements`.
pub(super) fn write_dict_elements(
    idx: usize,
    pairs: Vec<(Value, Value)>,
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<()> {
    let mut idxs = Vec::with_capacity(pairs.len() * 2);
    for (key, value) in pairs {
        idxs.push(key.serialize(elements, state)? as u64);
        idxs.push(value.serialize(elements, state)? as u64);
    }
    match &mut elements[idx].element {
        Some(element::Element::Dict(d)) => d.elements = idxs,
        _ => return error("Expected a dict"),
    }
    Ok(())
}

impl Serializable<Arc<Dict>> for Arc<Dict> {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Arc<Dict>> {
        if let Some(dict) = state.dicts.get(&id) {
            return Ok(dict.clone());
        }
        let element::Element::Dict(d) = element_at(id, elements)? else {
            return error("Expected a dict");
        };
        let mark = state.deferred_mark();
        state.trace_first_visit(id);
        if d.elements.len() % 2 != 0 {
            return data_error("Corrupt pup value: dict has a key without a value");
        }
        let key_type = ValueType::deserialize(d.key_type as usize, elements, state)?;
        let value_type = ValueType::deserialize(d.value_type as usize, elements, state)?;
        let dict = Arc::new(Dict::new(key_type, value_type)?);
        state.dicts.insert(id, dict.clone());
        state.fill_or_defer(mark, DeferredFill::Dict(id, dict.clone()), elements)?;
        Ok(dict)
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        if let Some(idx) = state.with_id.get(&self.id()) {
            return Ok(*idx);
        }
        let mark = state.deferred_mark();
        let idx = elements.len();
        elements.push(Element::default());
        state.with_id.insert(self.id(), idx);
        state.trace_first_visit(idx);
        // The types directly, not wrapped in `Value`s: the reader reads them as
        // bare `ValueType`s, one nesting level each, not two. As is, for the
        // same reason as a list's element type, see `List::serialize`.
        let key_type = self.key_type().serialize(elements, state)? as u64;
        let value_type = self.value_type().serialize(elements, state)? as u64;
        elements[idx].element = Some(element::Element::Dict(model::Dict {
            key_type,
            value_type,
            elements: Vec::new(),
        }));
        let pairs = self.elements();
        state.write_or_defer(mark, DeferredWrite::Dict { idx, pairs }, elements)?;
        Ok(idx)
    }
}
