use super::super::errors::{CrushResult, error};
use super::super::value::{Value, ValueType};
use super::model;
use super::model::{Element, element};
use super::{DeferredFill, DeferredWrite, DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::data::list::List;
use crate::util::identity_arc::Identity;
use std::sync::Arc;

/// Fills in the elements of `list` from list element `id` -- the half of
/// `List::deserialize` that `DeserializationState::fill_or_defer` may postpone, as it
/// does a struct's members.
pub(super) fn fill_list_elements(
    id: usize,
    list: &Arc<List>,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<()> {
    let element::Element::List(l) = element_at(id, elements)? else {
        return error("Expected a list");
    };
    for el_id in &l.elements {
        list.append(&mut vec![Value::deserialize(*el_id as usize, elements, state)?])?;
    }
    Ok(())
}

/// Writes the elements of the list whose element is at `idx`, mirroring
/// `fill_list_elements`.
pub(super) fn write_list_elements(
    idx: usize,
    values: Vec<Value>,
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<()> {
    let mut idxs = Vec::with_capacity(values.len());
    for value in values {
        idxs.push(value.serialize(elements, state)? as u64);
    }
    match &mut elements[idx].element {
        Some(element::Element::List(l)) => l.elements = idxs,
        _ => return error("Expected a list"),
    }
    Ok(())
}

impl Serializable<Arc<List>> for Arc<List> {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Arc<List>> {
        if let Some(list) = state.lists.get(&id) {
            return Ok(list.clone());
        }
        let element::Element::List(l) = element_at(id, elements)? else {
            return error("Expected a list");
        };
        let mark = state.deferred_mark();
        state.trace_first_visit(id);
        let element_type = ValueType::deserialize(l.element_type as usize, elements, state)?;
        let list = Arc::new(List::new(element_type, []));
        state.lists.insert(id, list.clone());
        state.fill_or_defer(mark, DeferredFill::List(id, list.clone()), elements)?;
        Ok(list)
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
        // The type directly, not wrapped in a `Value`: the reader reads it as a
        // bare `ValueType`, one nesting level, not two. As is, not
        // materialized: a stream element arrives as a live stream (see
        // `stream_mux`), so a `list<table_input_stream>` still holds streams.
        let type_idx = self.element_type().serialize(elements, state)?;
        elements[idx].element = Some(element::Element::List(model::List {
            element_type: type_idx as u64,
            elements: Vec::new(),
        }));
        let values = self.iter().collect();
        state.write_or_defer(mark, DeferredWrite::List { idx, values }, elements)?;
        Ok(idx)
    }
}
