/**
Code related to Table, TableInputStream and
 */
use crate::lang::errors::{CrushError, CrushResult, command_error, data_error, eof_error, error};
use crate::lang::pipe::TableStreamReader;
use crate::lang::serialization::model::{Element, element};
use crate::lang::serialization::{DeserializationState, Serializable, SerializationState, element_at, model};
use crate::lang::value::ValueType;
use crate::lang::value::materialize::{MaterializeResult, Materializer};
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::{data::r#struct::Struct, value::Value};
use chrono::Duration;
use std::collections::HashSet;
use std::sync::Arc;

#[derive(Clone)]
pub struct Table {
    types: Arc<[ColumnType]>,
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
        Table::from((Arc::<[ColumnType]>::from(types), rows))
    }
}

impl From<(Arc<[ColumnType]>, Vec<Row>)> for Table {
    fn from((types, rows): (Arc<[ColumnType]>, Vec<Row>)) -> Self {
        Table {
            types,
            rows: Box::from(rows),
            materialized: false,
        }
    }
}

impl Table {
    /// A table of `rows`, already materialized: a later `materialize` returns it as it is.
    pub(crate) fn materialized(types: Vec<ColumnType>, rows: Vec<Row>) -> Table {
        Table {
            types: types.into(),
            rows: Box::from(rows),
            materialized: true,
        }
    }

    /// A copy of this table with its cells materialized, as part of the materialization
    /// `m`; this table itself if it was materialized already.
    pub(crate) fn materialize_in(&self, m: &mut Materializer) -> MaterializeResult<Table> {
        if self.materialized {
            Ok(self.clone())
        } else {
            let rows = self
                .rows
                .iter()
                .enumerate()
                .map(|(idx, r)| r.clone().materialize_in(m, &self.types, idx))
                .collect::<MaterializeResult<Vec<_>>>()?;
            Ok(Table::materialized(ColumnType::materialize(&self.types)?, rows))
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

    /// The table's columns, shared: cloning them never copies the column list.
    pub fn column_types(&self) -> &Arc<[ColumnType]> {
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

    /// This row with its cells materialized, as part of the materialization `m`: row
    /// `idx` of a table whose columns are `types`, which name a failure's place.
    pub(crate) fn materialize_in(
        mut self,
        m: &mut Materializer,
        types: &[ColumnType],
        idx: usize,
    ) -> MaterializeResult<Row> {
        Ok(Row {
            cells: self
                .cells
                .drain(..)
                .enumerate()
                .map(|(col, c)| {
                    c.materialize_in(m).map_err(|e| {
                        e.at(|| match types.get(col) {
                            Some(t) => format!(".{}", t.name()),
                            None => format!("[{}]", col),
                        })
                        .at(|| format!("[{}]", idx))
                    })
                })
                .collect::<MaterializeResult<Vec<_>>>()?,
        })
    }
}

impl From<Row> for Vec<Value> {
    fn from(row: Row) -> Vec<Value> {
        row.cells
    }
}

// `ColumnFormat`/`ColumnType` themselves, along with their self-contained methods and
// `Display` impl, now live in the standalone `types` crate (see that crate's docs) and are
// re-exported here under their traditional path. `ColumnType::materialize` couldn't move
// with them -- it depends on `ValueType::materialize`, which needs `crush`-only
// `CrushResult`/`command_error` -- so it's an extension trait here instead, exactly like
// `ValueTypeExt` in `crush-lang/src/value/value_type.rs`.
pub use types::{ColumnFormat, ColumnType};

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

/// `ColumnType::materialize` needs `crush`-only `CrushResult`/`command_error` (via
/// `ValueType::materialize`), so it can't live in the standalone `types` crate alongside
/// `ColumnType` itself -- see that crate's docs. Called exactly like an inherent
/// associated function (`ColumnType::materialize(cols)`); this trait only needs to be in
/// scope.
pub trait ColumnTypeExt {
    fn materialize(input: &[ColumnType]) -> CrushResult<Vec<ColumnType>>;
}

impl ColumnTypeExt for ColumnType {
    fn materialize(input: &[ColumnType]) -> CrushResult<Vec<ColumnType>> {
        let mut res = Vec::new();

        for col in input.iter() {
            res.push(ColumnType::with_any(
                col.name_any().clone(),
                col.format,
                col.cell_type.materialize()?,
                col.help_any().clone(),
            ));
        }
        Ok(res)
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
            if field.name() == needle {
                return Ok(idx);
            }
        }
        command_error(
            format!(
                "Unknown column {}, available columns are {}",
                needle,
                self.iter()
                    .map(|t| t.name().to_string())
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
                ColumnType::new_with_format_from_string(name, c.format, c.cell_type.clone(), c.help().to_string())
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
        if let element::Element::Table(lt) = element_at(id, elements)? {
            let mut column_types = Vec::new();
            let mut rows = Vec::new();
            for ct in &lt.column_types {
                column_types.push(ColumnType::deserialize(*ct as usize, elements, state)?);
            }
            for r in &lt.rows {
                let row = Row::deserialize(*r as usize, elements, state)?;
                // Builtins index `row.cells()[column]` directly, and unlike a
                // `TableInputStream` (whose `recv` validates every row), reading a
                // `Table` checks nothing -- so a row off the wire whose width
                // disagrees with the columns must be rejected here.
                if row.cells().len() != column_types.len() {
                    return data_error(format!(
                        "Corrupt pup value: table row has {} cells, but the table has {} columns",
                        row.cells().len(),
                        column_types.len()
                    ));
                }
                rows.push(row);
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
        // As is, for the same reason as a list's element type (see
        // `List::serialize`): a stream cell arrives as a live stream.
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
