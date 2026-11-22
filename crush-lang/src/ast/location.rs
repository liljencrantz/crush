use crate::lang::errors::{CrushResult, error};
use crate::lang::serialization::model::{Element, element};
use crate::lang::serialization::{DeserializationState, Serializable, SerializationState, model};

/// Defined in the standalone `types` crate (see that crate's docs) so `AnyStr::Slice` -- and
/// the `#[signature(...)]` macro, which also depends on `types` -- can use it; re-exported
/// here under its traditional path so every existing `crate::lang::ast::location::Location`
/// import keeps working. Only the `Serializable` impl below (which needs this crate's own
/// serialization machinery) stays here rather than moving to `types`.
pub use types::Location;

impl Serializable<Location> for Location {
    fn deserialize(
        id: usize,
        elements: &[Element],
        _state: &mut DeserializationState,
    ) -> CrushResult<Location> {
        match elements[id]
            .element
            .as_ref()
            .ok_or(format!("Expected a location"))?
        {
            element::Element::Location(l) => Ok(Location::new(l.start as usize, l.end as usize)),
            _ => error("Expected a location"),
        }
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        _state: &mut SerializationState,
    ) -> CrushResult<usize> {
        let idx = elements.len();
        elements.push(Element {
            element: Some(element::Element::Location(model::Location {
                start: self.start as u64,
                end: self.end as u64,
            })),
        });
        Ok(idx)
    }
}
