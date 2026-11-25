use crate::data::table::ColumnFormat;
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::{CrushResult, error};
use crate::lang::serialization::model;
use crate::lang::serialization::model::{Element, element};
use crate::lang::serialization::{DeserializationState, Serializable, SerializationState, element_at};
use crate::lang::value::Value;

// Plain functions, not `TryFrom`/`Into` impls -- `ColumnFormat` now lives in the standalone
// `types` crate (see that crate's docs), and implementing a foreign trait for a foreign
// type is blocked by the orphan rule.
fn column_format_from_i32(value: i32) -> CrushResult<ColumnFormat> {
    match value {
        0 => Ok(ColumnFormat::None),
        1 => Ok(ColumnFormat::Percentage),
        2 => Ok(ColumnFormat::Temperature),
        3 => Ok(ColumnFormat::ByteUnit),
        _ => error("Unknown column format"),
    }
}

fn column_format_to_i32(format: ColumnFormat) -> i32 {
    match format {
        ColumnFormat::None => 0,
        ColumnFormat::Percentage => 1,
        ColumnFormat::Temperature => 2,
        ColumnFormat::ByteUnit => 3,
    }
}

/// `ColumnType::deserialize`, also returning its size in type nodes -- memoized
/// and charged against the type-node budget for the same reason as
/// `value_type_serializer::deserialize_value_type_sized`, which a column's cell
/// type (and a table type's columns) recurse through.
pub(super) fn deserialize_column_type_sized(
    id: usize,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<(ColumnType, usize)> {
    if let Some((c, size)) = state.column_types.get(&id).cloned() {
        state.charge_type_nodes(size)?;
        return Ok((c, size));
    }
    state.charge_type_nodes(1)?;
    if let element::Element::ColumnType(t) = element_at(id, elements)? {
        let name = String::deserialize(t.name as usize, elements, state)?;
        let format = column_format_from_i32(t.format)?;
        let (cell_type, cell_size) =
            super::value_type_serializer::deserialize_value_type_sized(t.r#type as usize, elements, state)?;
        // The wire format has no help field yet, so a deserialized ColumnType's help
        // text is always empty -- there's nothing to recover it from.
        let column = ColumnType::new_with_format_from_string(name, format, cell_type, String::new());
        let size = cell_size.saturating_add(1);
        state.column_types.insert(id, (column.clone(), size));
        Ok((column, size))
    } else {
        error("Expected a table")
    }
}

pub(super) fn deserialize_column_type_sized_into(
    size: &mut usize,
    id: usize,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<ColumnType> {
    let (c, s) = deserialize_column_type_sized(id, elements, state)?;
    *size = size.saturating_add(s);
    Ok(c)
}

impl Serializable<ColumnType> for ColumnType {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<ColumnType> {
        Ok(deserialize_column_type_sized(id, elements, state)?.0)
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        let idx = elements.len();
        elements.push(model::Element::default());
        let mut stype = model::ColumnType::default();
        stype.name = self.name().to_string().serialize(elements, state)? as u64;
        stype.r#type = self.cell_type.serialize(elements, state)? as u64;
        stype.format = column_format_to_i32(self.format);
        elements[idx].element = Some(element::Element::ColumnType(stype));
        Ok(idx)
    }
}

impl Serializable<Row> for Row {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Row> {
        if let element::Element::Row(r) = element_at(id, elements)? {
            let mut cells = Vec::new();
            for c in &r.cells {
                cells.push(Value::deserialize(*c as usize, elements, state)?);
            }
            Ok(Row::new(cells))
        } else {
            error("Expected a table")
        }
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        let idx = elements.len();
        elements.push(model::Element::default());
        let mut srow = model::Row::default();
        for r in self.cells() {
            srow.cells.push(r.serialize(elements, state)? as u64);
        }
        elements[idx].element = Some(element::Element::Row(srow));
        Ok(idx)
    }
}
