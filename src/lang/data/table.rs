use crate::lang::any_str::AnyStr;
/**
Code related to Table, TableInputStream and
 */
use crate::lang::errors::{CrushError, CrushResult, command_error, eof_error, error};
use crate::lang::pipe::TableStreamReader;
use crate::lang::serialization::model::{Element, element};
use crate::lang::serialization::{DeserializationState, Serializable, SerializationState, model};
use crate::lang::value::ValueType;
use crate::lang::{data::r#struct::Struct, value::Value};
use chrono::Duration;
use std::collections::HashSet;
use std::fmt::{Display, Formatter};
use std::sync::Arc;

#[derive(Clone)]
pub struct Table {
    types: Vec<ColumnType>,
    rows: Box<[Row]>,
    materialized: bool,
}

// `materialized` is an internal bookkeeping flag (whether nested stream values have been
// eagerly resolved), not part of a table's logical content, so it's deliberately excluded
// here: two tables with identical types and rows are equal regardless of which one happens
// to have been materialized.
impl PartialEq for Table {
    fn eq(&self, other: &Table) -> bool {
        self.types == other.types && self.rows == other.rows
    }
}

impl PartialOrd for Table {
    fn partial_cmp(&self, other: &Table) -> Option<std::cmp::Ordering> {
        match self.types.partial_cmp(&other.types) {
            Some(std::cmp::Ordering::Equal) => self.rows.partial_cmp(&other.rows),
            other => other,
        }
    }
}

pub struct Iter {
    table: Table,
    idx: usize,
}

impl Iterator for Iter {
    type Item = Row;

    fn next(&mut self) -> Option<Self::Item> {
        self.idx += 1;
        if let Ok(v) = self.table.row(self.idx - 1) {
            Some(v)
        } else {
            None
        }
    }
}

impl From<(Vec<ColumnType>, Vec<Row>)> for Table {
    fn from((types, rows): (Vec<ColumnType>, Vec<Row>)) -> Self {
        Table {
            types,
            rows: Box::from(rows),
            materialized: false,
        }
    }
}

impl Table {
    pub fn materialize(&self) -> CrushResult<Table> {
        if self.materialized {
            Ok(self.clone())
        } else {
            let rows: Vec<Row> = self
                .rows
                .to_vec()
                .drain(..)
                .map(|r| r.materialize())
                .collect::<CrushResult<Vec<_>>>()?;
            Ok(Table {
                types: ColumnType::materialize(&self.types)?,
                materialized: true,
                rows: Box::from(rows),
            })
        }
    }

    pub fn iter(&self) -> Iter {
        Iter {
            table: self.clone(),
            idx: 0,
        }
    }

    pub fn types(&self) -> &[ColumnType] {
        &self.types
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn row(&self, idx: usize) -> CrushResult<Row> {
        if idx >= self.rows.len() {
            error("Index out of bounds")
        } else {
            Ok(self.rows[idx].clone())
        }
    }
}

impl Into<Value> for Table {
    fn into(self) -> Value {
        Value::Table(Arc::new(self))
    }
}

impl Into<Value> for Arc<Table> {
    fn into(self) -> Value {
        Value::Table(self)
    }
}

pub struct TableReader {
    idx: usize,
    rows: Arc<Table>,
}

impl TableReader {
    pub fn new(rows: Arc<Table>) -> TableReader {
        TableReader { idx: 0, rows }
    }
}

impl TableStreamReader for TableReader {
    fn read(&mut self) -> Result<Row, CrushError> {
        if self.idx >= self.rows.len() {
            return eof_error();
        }
        self.idx += 1;
        Ok(self.rows.rows[self.idx - 1].clone())
    }

    fn read_timeout(&mut self, _timeout: Duration) -> CrushResult<Row> {
        self.read()
    }

    fn types(&self) -> &[ColumnType] {
        self.rows.types()
    }
}

#[derive(PartialEq, PartialOrd, Eq, Hash, Clone)]
pub struct Row {
    cells: Vec<Value>,
}

impl Row {
    pub fn new(cells: Vec<Value>) -> Row {
        Row { cells }
    }

    pub fn cells(&self) -> &Vec<Value> {
        &self.cells
    }

    pub fn into_cells(self) -> Vec<Value> {
        self.cells
    }

    pub fn into_struct(self, types: &[ColumnType]) -> Struct {
        Struct::from_vec(self.cells, types.to_vec())
    }

    pub fn push(&mut self, value: Value) {
        self.cells.push(value);
    }

    pub fn append(&mut self, values: &mut Vec<Value>) {
        self.cells.append(values);
    }

    pub fn materialize(mut self) -> CrushResult<Row> {
        Ok(Row {
            cells: self
                .cells
                .drain(..)
                .map(|c| c.materialize())
                .collect::<CrushResult<Vec<_>>>()?,
        })
    }
}

impl From<Row> for Vec<Value> {
    fn from(row: Row) -> Vec<Value> {
        row.cells
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ColumnFormat {
    None,
    Percentage,
    Temperature,
    ByteUnit,
}

#[derive(Clone, Debug)]
pub struct ColumnType {
    name: AnyStr,
    pub format: ColumnFormat,
    pub cell_type: ValueType,
    help: AnyStr,
}

// `help` is documentation, not logical content -- and, unlike `name`/`format`/`cell_type`,
// isn't even preserved across serialization (the wire format has no field for it yet, see
// table_serializer.rs), so a deserialized ColumnType's `help` is always empty. Excluding it
// here (the same way Table excludes its own `materialized` bookkeeping flag above) means two
// columns with the same name/format/type are still equal regardless of what, if anything,
// documents either one -- including a column that just round-tripped through serialization.
impl PartialEq for ColumnType {
    fn eq(&self, other: &ColumnType) -> bool {
        self.name == other.name && self.format == other.format && self.cell_type == other.cell_type
    }
}

impl Eq for ColumnType {}

impl std::hash::Hash for ColumnType {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.name.hash(state);
        self.format.hash(state);
        self.cell_type.hash(state);
    }
}

impl PartialOrd for ColumnType {
    fn partial_cmp(&self, other: &ColumnType) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ColumnType {
    fn cmp(&self, other: &ColumnType) -> std::cmp::Ordering {
        (&self.name, self.format, &self.cell_type).cmp(&(&other.name, other.format, &other.cell_type))
    }
}

pub fn find_string_columns(input: &[ColumnType], mut cfg: Vec<String>) -> Vec<usize> {
    if cfg.is_empty() {
        input
            .iter()
            .enumerate()
            .filter(|(_, column)| match column.cell_type {
                ValueType::File | ValueType::String => true,
                _ => false,
            })
            .map(|(idx, _)| idx)
            .collect()
    } else {
        let yas: HashSet<String> = cfg.drain(..).collect();
        input
            .iter()
            .enumerate()
            .filter(|(_, column)| yas.contains(column.name()))
            .map(|(idx, _c)| idx)
            .collect()
    }
}

impl ColumnType {
    pub fn name(&self) -> &str {
        self.name.as_ref()
    }

    pub fn help(&self) -> &str {
        self.help.as_ref()
    }

    pub fn materialize(input: &[ColumnType]) -> CrushResult<Vec<ColumnType>> {
        let mut res = Vec::new();

        for col in input.iter() {
            res.push(ColumnType {
                name: col.name.clone(),
                format: col.format,
                cell_type: col.cell_type.materialize()?,
                help: col.help.clone(),
            });
        }
        Ok(res)
    }

    pub const fn new(name: &'static str, cell_type: ValueType, help: &'static str) -> ColumnType {
        ColumnType {
            name: AnyStr::Borrowed(name),
            format: ColumnFormat::None,
            cell_type,
            help: AnyStr::Borrowed(help),
        }
    }

    pub fn new_from_string(name: String, cell_type: ValueType, help: String) -> ColumnType {
        ColumnType {
            name: name.into(),
            format: ColumnFormat::None,
            cell_type,
            help: AnyStr::Owned(help),
        }
    }

    pub const fn new_with_format(
        name: &'static str,
        format: ColumnFormat,
        cell_type: ValueType,
        help: &'static str,
    ) -> ColumnType {
        ColumnType {
            name: AnyStr::Borrowed(name),
            format,
            cell_type,
            help: AnyStr::Borrowed(help),
        }
    }

    pub fn new_with_format_from_string(
        name: String,
        format: ColumnFormat,
        cell_type: ValueType,
        help: String,
    ) -> ColumnType {
        ColumnType {
            name: name.into(),
            format,
            cell_type,
            help: AnyStr::Owned(help),
        }
    }
}

impl Display for ColumnType {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.name.fmt(f)?;
        f.write_str("=")?;
        self.cell_type.subfmt(f)
    }
}

pub trait ColumnVec {
    fn find(&self, needle: &str) -> CrushResult<usize>;

    /// Returns a copy of this column list where any column whose name collides with an
    /// earlier column's name has been renamed by appending `_2`, `_3`, etc. (repeating
    /// until the generated name is unique), so the result is always safe to use as a
    /// stream/table signature. Used by commands like `zip`, `group` and `select` that
    /// build their output columns by combining names from more than one source and can't
    /// otherwise guarantee those names don't collide.
    fn deduplicate_names(&self) -> Vec<ColumnType>;
}

impl ColumnVec for &[ColumnType] {
    fn find(&self, needle: &str) -> CrushResult<usize> {
        for (idx, field) in self.iter().enumerate() {
            if field.name.as_ref() == needle {
                return Ok(idx);
            }
        }
        command_error(
            format!(
                "Unknown column {}, available columns are {}",
                needle,
                self.iter()
                    .map(|t| t.name.to_string())
                    .collect::<Vec<String>>()
                    .join(", "),
            )
            .as_str(),
        )
    }

    fn deduplicate_names(&self) -> Vec<ColumnType> {
        let mut seen = HashSet::new();
        self.iter()
            .map(|c| {
                let mut name = c.name().to_string();
                let mut version = 1;
                while seen.contains(&name) {
                    version += 1;
                    name = format!("{}_{}", c.name(), version);
                }
                seen.insert(name.clone());
                ColumnType::new_with_format_from_string(name, c.format, c.cell_type.clone(), c.help.to_string())
            })
            .collect()
    }
}

impl Serializable<Arc<Table>> for Arc<Table> {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<Arc<Table>> {
        if let element::Element::Table(lt) = elements[id].element.as_ref().unwrap() {
            let mut column_types = Vec::new();
            let mut rows = Vec::new();
            for ct in &lt.column_types {
                column_types.push(ColumnType::deserialize(*ct as usize, elements, state)?);
            }
            for r in &lt.rows {
                rows.push(Row::deserialize(*r as usize, elements, state)?);
            }
            Ok(Arc::new(Table::from((column_types, rows))))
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
        let mut stable = model::Table::default();
        for t in self.types() {
            stable
                .column_types
                .push(t.serialize(elements, state)? as u64);
        }
        for r in self.rows.iter() {
            stable.rows.push(r.serialize(elements, state)? as u64);
        }
        elements[idx].element = Some(element::Element::Table(stable));
        Ok(idx)
    }
}
