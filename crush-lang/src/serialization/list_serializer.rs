use super::super::errors::{CrushResult, error};
use super::super::value::{Value, ValueType};
use super::model;
use super::model::{Element, element};
use super::{DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::data::list::List;
use crate::lang::value::value_type::ValueTypeExt;
use crate::util::identity_arc::Identity;
use std::collections::hash_map::Entry;
use std::sync::Arc;

impl Serializable<Arc<List>> for Arc<List> {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Arc<List>> {
        match state.lists.entry(id) {
            Entry::Occupied(o) => Ok(o.get().clone()),
            Entry::Vacant(_) => {
                if let element::Element::List(l) = element_at(id, elements)? {
                    state.trace_first_visit(id);
                    let element_type =
                        ValueType::deserialize(l.element_type as usize, elements, state)?;
                    let list = Arc::new(List::new(element_type, []));
                    state.lists.insert(id, list.clone());

                    for el_id in &l.elements {
                        list.append(&mut vec![Value::deserialize(
                            *el_id as usize,
                            elements,
                            state,
                        )?])?;
                    }
                    Ok(list)
                } else {
                    error("Expected a list")
                }
            }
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
                state.trace_first_visit(idx);

                // The type directly, not wrapped in a `Value`: the reader reads it as a
                // bare `ValueType`, one nesting level, not two. Materialized, since any
                // stream element is drained into its concrete value on the way out (see
                // `Value::serialize`), so a `list<table_input_stream>` arrives holding
                // tables.
                let type_idx = self.element_type().materialize()?.serialize(elements, state)?;
                let mut ll = model::List::default();
                ll.elements.reserve(self.len());
                for el in self.iter() {
                    ll.elements.push(el.serialize(elements, state)? as u64)
                }
                ll.element_type = type_idx as u64;
                elements[idx] = model::Element {
                    element: Some(element::Element::List(ll)),
                };
                Ok(idx)
            }
        }
    }
}
