use crate::lang::data::r#struct::{ElementContext, fmt_element};
use crate::data::dict::Dict;
/// The crush type used for storing lists of data
use crate::lang::command::Command;
use crate::lang::data::r#struct::Struct;
use crate::lang::errors::{CrushResult, command_error, error};
use crate::lang::pipe::Stream;
use crate::lang::signature::binary_input::BinaryInput;
use crate::lang::signature::files::Files;
use crate::lang::state::scope::Scope;
use crate::lang::vec_reader::VecReader;
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::value::materialize::{MaterializeResult, Materializer};
use crate::lang::{value::Value, value::ValueType};
use crate::util::display_non_recursive::DisplayNonRecursive;
use crate::util::identity_arc::Identity;
use crate::util::replace::Replace;
use std::collections::HashSet;
use std::fmt::{Display, Formatter};
use std::ops::Deref;
use std::sync::Arc;
use parking_lot::Mutex;

pub struct List {
    cell_type: ValueType,
    cells: Mutex<Vec<Value>>,
}

pub struct Iter {
    list: Vec<Value>,
    idx: usize,
}

impl Iterator for Iter {
    type Item = Value;

    fn next(&mut self) -> Option<Self::Item> {
        self.idx += 1;
        if self.idx <= self.list.len() {
            Some(self.list.replace(self.idx - 1, Value::Empty))
        } else {
            None
        }
    }
}

impl Identity for List {
    fn id(&self) -> u64 {
        self as *const List as u64
    }
}

macro_rules! dump_to {
    ($name:ident, $destination_type:ident, $value_type:ident, $convert:expr) => {
        dump_to!($name, $destination_type, $value_type, ValueType::$value_type, $convert);
    };
    ($name:ident, $destination_type:ident, $value_type:ident, $expected_type:expr, $convert:expr) => {
        #[allow(unused)]
        pub fn $name(&self, destination: &mut Vec<$destination_type>) -> CrushResult<()> {
            if !$expected_type.is_compatible_with(&self.element_type()) {
                error("Wrong list type")
            } else {
                let cells = self.cells.lock();
                for el in cells.iter() {
                    match el {
                        Value::$value_type(s) => destination.push($convert(s)),
                        _ => return error("Wrong element type"),
                    }
                }
                Ok(())
            }
        }
    };
}

impl List {
    /// Shared by `set`/`append`/`insert`: all three need to reject a value whose type
    /// doesn't match this list's own element type, with the same detailed message --
    /// previously duplicated 3x, with `set`'s own copy silently drifting to a bare
    /// "Invalid argument type" with none of the detail the other two give. The value is
    /// stored, so it is checked by `ValueTypeExt::stores`: a list or dict element by the
    /// element types it declares, never by what it happens to hold right now.
    fn check_cell_type(&self, value: &Value) -> CrushResult<()> {
        if !self.cell_type.stores(value) {
            return command_error(format!(
                "Invalid argument type. Tried to insert a value of type `{}` into a list of type `{}`",
                value.value_type().brief(),
                self.cell_type.brief()
            ));
        }
        Ok(())
    }

    pub fn new(cell_type: ValueType, cells: impl Into<Vec<Value>>) -> List {
        List {
            cell_type,
            cells: Mutex::new(cells.into()),
        }
    }

    /// A list of `cells`, of the element type `infer_element_type` gives them.
    pub fn new_without_type(cells: Vec<Value>) -> List {
        List::new(infer_element_type(cells.iter().map(|c| c.value_type())), cells)
    }

    pub fn len(&self) -> usize {
        let cells = self.cells.lock();
        cells.len()
    }

    pub fn get(&self, idx: usize) -> CrushResult<Value> {
        let cells = self.cells.lock();
        Ok(cells
            .get(idx)
            .ok_or_else(|| {
                format!(
                    "Index out of bounds. Tried to get element {} in a list with {} elements.",
                    idx,
                    cells.len()
                )
            })?
            .clone())
    }

    pub fn set(&self, idx: usize, value: Value) -> CrushResult<()> {
        self.check_cell_type(&value)?;
        let mut cells = self.cells.lock();
        if idx >= cells.len() {
            return error("Index out of range");
        }

        cells[idx] = value;

        Ok(())
    }

    pub fn iter(&self) -> Iter {
        Iter {
            list: self.cells.lock().to_vec(),
            idx: 0,
        }
    }

    pub fn append(&self, new_cells: &mut Vec<Value>) -> CrushResult<()> {
        // Type-check before taking the cells lock: checking a value may walk an
        // `Any`-typed list's elements (which locks it), so appending a list to itself
        // must not already hold our own lock.
        for v in new_cells.iter() {
            self.check_cell_type(v)?;
        }
        self.cells.lock().append(new_cells);
        Ok(())
    }

    pub fn pop(&self) -> Option<Value> {
        let mut cells = self.cells.lock();
        cells.pop()
    }

    pub fn clear(&self) {
        let mut cells = self.cells.lock();
        cells.clear();
    }

    pub fn remove(&self, idx: usize) -> CrushResult<Value> {
        let mut cells = self.cells.lock();
        if idx >= cells.len() {
            return command_error(format!(
                "Index out of bounds. Tried to remove element {} in a list with {} elements.",
                idx,
                cells.len()
            ));
        }
        Ok(cells.remove(idx))
    }

    pub fn insert(&self, idx: usize, value: Value) -> CrushResult<()> {
        self.check_cell_type(&value)?;
        let mut cells = self.cells.lock();
        if idx > cells.len() {
            return command_error(format!(
                "Index out of bounds. Tried to insert a value at index {} in a list of length {}.",
                idx,
                cells.len()
            ));
        }
        cells.insert(idx, value);
        Ok(())
    }

    pub fn slice(&self, from: usize, to: usize) -> CrushResult<List> {
        let cells = self.cells.lock();
        let res = cells[from..to].to_vec();
        Ok(List::new(self.cell_type.clone(), res))
    }

    pub fn truncate(&self, idx: usize) {
        let mut cells = self.cells.lock();
        cells.truncate(idx);
    }

    pub fn peek(&self) -> Option<Value> {
        let cells = self.cells.lock();
        // Not `cells.get(cells.len() - 1)`: on an empty list, `cells.len() - 1`
        // underflows and panics instead of returning the `None` this function's own
        // signature already promises. `last()` handles the empty case correctly.
        cells.last().cloned()
    }

    pub fn element_type(&self) -> ValueType {
        self.cell_type.clone()
    }

    pub fn list_type(&self) -> ValueType {
        ValueType::list(self.cell_type.clone())
    }

    /// A copy of this list with its elements materialized, as part of the
    /// materialization `m`. The elements are copied out first, so the list's lock isn't
    /// held while they are materialized (one of them may lead back to this list).
    pub(crate) fn materialize_in(&self, m: &mut Materializer) -> MaterializeResult<List> {
        let cells = self.cells.lock().clone();
        let vec = cells
            .into_iter()
            .enumerate()
            .map(|(idx, c)| c.materialize_in(m).map_err(|e| e.at(|| format!("[{}]", idx))))
            .collect::<MaterializeResult<Vec<_>>>()?;
        Ok(List {
            cell_type: self.cell_type.materialize()?,
            cells: Mutex::from(vec),
        })
    }

    pub fn copy(&self) -> List {
        let cells = self.cells.lock();
        List {
            cell_type: self.cell_type.clone(),
            cells: Mutex::new(cells.clone()),
        }
    }

    /// Every element as a type, read by `Value::as_type`: a type, a class or a mixin.
    /// An element that is none of those fails, naming its index.
    pub fn dump_type(&self, destination: &mut Vec<ValueType>) -> CrushResult<()> {
        let cells = self.cells.lock();
        for (idx, el) in cells.iter().enumerate() {
            match el.as_type() {
                Ok(t) => destination.push((*t).clone()),
                Err(e) => return command_error(format!("The element at index {}: {}", idx, e.message())),
            }
        }
        Ok(())
    }

    pub fn dump_value(&self, destination: &mut Vec<Value>) -> CrushResult<()> {
        let cells = self.cells.lock();
        for el in cells.iter() {
            destination.push(el.clone());
        }
        Ok(())
    }

    pub fn stream(&self) -> Stream {
        Box::new(VecReader::new(
            self.iter().collect(),
            self.cell_type.clone(),
        ))
    }

    pub fn dump_dict(&self, destination: &mut Vec<Dict>) -> CrushResult<()> {
        let cells = self.cells.lock();
        for el in cells.iter() {
            match el {
                Value::Dict(s) => destination.push(s.copy()),
                _ => return error("Wrong element type"),
            }
        }
        Ok(())
    }

    pub fn dump_binary_input(&self, destination: &mut Vec<BinaryInput>) -> CrushResult<()> {
        let cells = self.cells.lock();
        for el in cells.iter() {
            match el {
                Value::File(s) => destination.push(BinaryInput::File(s.clone())),
                Value::String(s) => destination.push(BinaryInput::String(s.clone())),
                Value::Binary(s) => destination.push(BinaryInput::Binary(s.clone())),
                Value::BinaryInputStream(s) => {
                    destination.push(BinaryInput::BinaryInputStream(s.deref().clone()))
                }
                Value::Glob(s) => destination.push(BinaryInput::Glob((**s).clone())),
                Value::Regex(re) => destination.push(BinaryInput::Regex(re.1.clone())),
                _ => return error("Wrong element type"),
            }
        }
        Ok(())
    }

    pub fn dump_files(&self, destination: &mut Vec<Files>) -> CrushResult<()> {
        let cells = self.cells.lock();
        for el in cells.iter() {
            match el {
                Value::File(s) => destination.push(Files::File(s.clone())),
                Value::Glob(s) => destination.push(Files::Glob((**s).clone())),
                Value::Regex(re) => destination.push(Files::Regex(re.1.clone())),
                _ => return error("Wrong element type"),
            }
        }
        Ok(())
    }

    pub fn dump_scope(&self, destination: &mut Vec<Scope>) -> CrushResult<()> {
        let cells = self.cells.lock();
        for el in cells.iter() {
            match el {
                Value::Scope(s) => destination.push(s.clone()),
                _ => return error("Wrong element type"),
            }
        }
        Ok(())
    }

    dump_to!(dump_string, String, String, |e: &arcstr::ArcStr| e.to_string());
    dump_to!(dump_integer, i128, Integer, |v: &i128| *v);
    dump_to!(dump_bool, bool, Bool, |v: &bool| *v);
    dump_to!(dump_float, f64, Float, |v: &f64| *v);
    dump_to!(dump_command, Command, Command, |c: &Command| c.clone());
    dump_to!(dump_struct, Struct, Struct, ValueType::empty_struct(), |s: &Struct| s.clone());
}
/// The element (or dict value) type inferred for a list (or dict) made of values of
/// `types` without one declared (`$list.of`, a list literal): the type they all share,
/// or `any` if they differ (or there are none).
pub fn infer_element_type(types: impl IntoIterator<Item = ValueType>) -> ValueType {
    let mut types = types.into_iter().collect::<HashSet<ValueType>>();
    if types.len() == 1 {
        types.drain().next().unwrap()
    } else {
        ValueType::Any
    }
}

impl DisplayNonRecursive for List {
    fn fmt_non_recursive(
        &self,
        f: &mut Formatter<'_>,
        seen: &mut HashSet<u64>,
    ) -> std::fmt::Result {
        if seen.contains(&self.id()) {
            return f.write_str("...");
        }
        seen.insert(self.id());

        f.write_str("[")?;
        let mut first = true;
        for cell in self.cells.lock().iter() {
            if first {
                first = false;
            } else {
                f.write_str(", ")?;
            }
            fmt_element(cell, f, seen, ElementContext::Literal)?;
        }
        f.write_str("]")?;
        Ok(())
    }
}

impl Display for List {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.fmt_from_root(f)
    }
}

impl PartialEq for List {
    fn eq(&self, other: &List) -> bool {
        if self.id() == other.id() {
            return true;
        }
        let us = self.cells.lock().clone();
        let them = other.cells.lock().clone();
        if us.len() != them.len() {
            return false;
        }
        for (v1, v2) in us.iter().zip(them.iter()) {
            if !v1.eq(v2) {
                return false;
            }
        }
        true
    }
}

impl Into<Value> for List {
    fn into(self) -> Value {
        Value::List(Arc::new(self))
    }
}

impl Into<Value> for Arc<List> {
    fn into(self) -> Value {
        Value::List(self)
    }
}
