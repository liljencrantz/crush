use super::super::errors::{CrushResult, data_error, error};
use super::super::value::{Value, ValueType};
use super::model;
use super::model::{Element, element};
use super::{DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::data::dict::Dict;
use crate::util::identity_arc::Identity;
use std::collections::hash_map::Entry;
use std::sync::Arc;

impl Serializable<Arc<Dict>> for Arc<Dict> {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Arc<Dict>> {
        match state.dicts.entry(id) {
            Entry::Occupied(o) => Ok(o.get().clone()),
            Entry::Vacant(_) => {
                if let element::Element::Dict(d) = element_at(id, elements)? {
                    if d.elements.len() % 2 != 0 {
                        return data_error("Corrupt pup value: dict has a key without a value");
                    }
                    let key_type = ValueType::deserialize(d.key_type as usize, elements, state)?;
                    let value_type =
                        ValueType::deserialize(d.value_type as usize, elements, state)?;
                    let dict = Arc::new(Dict::new(key_type, value_type)?);
                    state.dicts.insert(id, dict.clone());

                    for pair in d.elements[..].chunks(2) {
                        dict.insert(
                            Value::deserialize(pair[0] as usize, elements, state)?,
                            Value::deserialize(pair[1] as usize, elements, state)?,
                        )?;
                    }
                    Ok(dict)
                } else {
                    error("Expected a dict")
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

                let mut dd = model::Dict {
                    key_type: Value::Type(self.key_type().into()).serialize(elements, state)? as u64,
                    value_type: Value::Type(self.value_type().into()).serialize(elements, state)? as u64,
                    elements: Vec::with_capacity(self.len() * 2),
                };
                for (key, value) in self.elements() {
                    dd.elements.push(key.serialize(elements, state)? as u64);
                    dd.elements.push(value.serialize(elements, state)? as u64);
                }
                elements[idx].element = Some(element::Element::Dict(dd));

                Ok(idx)
            }
        }
    }
}
