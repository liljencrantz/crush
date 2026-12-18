use crate::lang::data::r#struct::{ElementContext, fmt_element};
use crate::lang::errors::{CrushResult, command_error, error, eof_error};
use crate::lang::pipe::TableStreamReader;
use crate::lang::value::value_type::ValueTypeExt;
use crate::lang::{data::table::ColumnType, data::table::Row, value::ClassMaterialization, value::Value, value::ValueType};
use crate::util::display_non_recursive::DisplayNonRecursive;
use crate::util::identity_arc::Identity;
use crate::util::replace::Replace;
use chrono::Duration;
use ordered_map::OrderedMap;
use std::cmp::Ordering;
use std::collections::HashSet;
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use parking_lot::Mutex;

thread_local! {
    // The ids of dicts currently being materialized on this thread, so a dict that
    // (directly or indirectly, possibly through an intervening list/struct) contains
    // itself is reported as an error instead of recursing forever.
    static MATERIALIZING: std::cell::RefCell<HashSet<u64>> = std::cell::RefCell::new(HashSet::new());
}

pub struct Dict {
    key_type: ValueType,
    value_type: ValueType,
    entries: Mutex<OrderedMap<Value, Value>>,
}

impl Identity for Dict {
    fn id(&self) -> u64 {
        self as *const Dict as u64
    }
}

impl Dict {
    pub fn new(key_type: ValueType, value_type: ValueType) -> CrushResult<Dict> {
        if !key_type.is_hashable() {
            error("Tried to create dict with unhashable key type")
        } else {
            Ok(Dict {
                key_type,
                value_type,
                entries: Mutex::new(OrderedMap::new()),
            })
        }
    }

    pub fn new_with_data(
        key_type: ValueType,
        value_type: ValueType,
        entries: OrderedMap<Value, Value>,
    ) -> CrushResult<Dict> {
        if !key_type.is_hashable() {
            error("Tried to create dict with unhashable key type")
        } else {
            Ok(Dict {
                key_type,
                value_type,
                entries: Mutex::new(entries),
            })
        }
    }

    pub fn len(&self) -> usize {
        let entries = self.entries.lock();
        entries.len()
    }

    pub fn clear(&self) {
        let mut entries = self.entries.lock();
        entries.clear()
    }

    pub fn copy(&self) -> Dict {
        let entries = self.entries.lock();
        Dict {
            key_type: self.key_type.clone(),
            value_type: self.value_type.clone(),
            entries: Mutex::new(entries.clone()),
        }
    }

    pub fn get(&self, key: &Value) -> Option<Value> {
        let entries = self.entries.lock();
        entries.get(key).map(|c| c.clone())
    }

    pub fn contains(&self, key: &Value) -> bool {
        let entries = self.entries.lock();
        entries.contains_key(key)
    }

    pub fn remove(&self, key: &Value) -> Option<Value> {
        let mut entries = self.entries.lock();
        entries.remove(key)
    }

    pub fn insert(&self, key: Value, value: Value) -> CrushResult<()> {
        // Type-check before taking the entries lock: checking an `Any`-typed dict value
        // walks its elements (`elements()` locks), so inserting a dict into itself
        // would otherwise deadlock on our own lock. Both are stored, so checked by
        // `ValueTypeExt::stores`: a list or dict by the element types it declares,
        // never by what it happens to hold right now.
        if !self.key_type.stores(&key) {
            return command_error(format!(
                "Invalid key type, expected `{}`, got `{}`.",
                self.key_type.brief(),
                key.value_type().brief()
            ));
        }
        if !self.value_type.stores(&value) {
            return command_error(format!(
                "Invalid value type, expected `{}`, got `{}`.",
                self.value_type.brief(),
                value.value_type().brief()
            ));
        }
        self.entries.lock().insert(key, value);
        Ok(())
    }

    pub fn key_type(&self) -> ValueType {
        self.key_type.clone()
    }

    pub fn value_type(&self) -> ValueType {
        self.value_type.clone()
    }
    pub fn dict_type(&self) -> ValueType {
        ValueType::Dict(
            Box::from(self.key_type.clone()),
            Box::from(self.value_type.clone()),
        )
    }

    pub fn elements(&self) -> Vec<(Value, Value)> {
        let entries = self.entries.lock();
        entries
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    pub fn materialize(&self) -> CrushResult<Dict> {
        self.materialize_with(ClassMaterialization::KeepWithoutStreams)
    }

    pub fn materialize_with(&self, classes: ClassMaterialization) -> CrushResult<Dict> {
        let id = self.id();
        if !MATERIALIZING.with(|m| m.borrow_mut().insert(id)) {
            return error("Can't materialize a dict that (directly or indirectly) contains itself");
        }
        let res = self.materialize_impl(classes);
        MATERIALIZING.with(|m| {
            m.borrow_mut().remove(&id);
        });
        res
    }

    fn materialize_impl(&self, classes: ClassMaterialization) -> CrushResult<Dict> {
        // Snapshot and release the lock *before* materializing each entry -- a value
        // being materialized can itself be (or contain) this same dict, and
        // materializing it recurses back into this method, which would try to lock
        // the same Mutex again on the same thread and deadlock if the lock were
        // still held here.
        let entries = self.entries.lock().clone();
        let mut map = OrderedMap::with_capacity(entries.len());
        for (k, v) in entries.iter() {
            map.insert(k.clone().materialize_with(classes)?, v.clone().materialize_with(classes)?);
        }
        Ok(Dict {
            key_type: self.key_type.materialize()?,
            value_type: self.value_type.materialize()?,
            entries: Mutex::new(map),
        })
    }
}

impl PartialEq for Dict {
    fn eq(&self, other: &Dict) -> bool {
        if self.id() == other.id() {
            return true;
        }
        let us = self.entries.lock().clone();
        let them = other.entries.lock().clone();
        if us.len() != them.len() {
            return false;
        }
        for (k, v) in us.iter() {
            let them_value = them.get(k);
            match them_value {
                None => return false,
                Some(v2) => {
                    if !v.eq(v2) {
                        return false;
                    }
                }
            }
        }
        true
    }
}

/// A dict in expression mode's dict literal syntax, `{a: 1, b: 2}` (its keys and values as
/// they display, so not necessarily a literal that parses back).
impl DisplayNonRecursive for Dict {
    fn fmt_non_recursive(
        &self,
        f: &mut Formatter<'_>,
        seen: &mut HashSet<u64>,
    ) -> std::fmt::Result {
        if seen.contains(&self.id()) {
            return f.write_str("...");
        }
        seen.insert(self.id());

        f.write_str("{")?;
        let entries = self.entries.lock();
        let mut first = true;
        for (k, v) in &mut entries.iter() {
            if first {
                first = false;
            } else {
                f.write_str(", ")?;
            }
            fmt_element(k, f, seen, ElementContext::Literal)?;
            f.write_str(": ")?;
            fmt_element(v, f, seen, ElementContext::Literal)?;
        }
        f.write_str("}")?;
        Ok(())
    }
}

impl Display for Dict {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), std::fmt::Error> {
        self.fmt_from_root(f)
    }
}

impl PartialOrd for Dict {
    fn partial_cmp(&self, _other: &Dict) -> Option<Ordering> {
        None
    }
}

pub struct DictReader {
    list: Vec<(Value, Value)>,
    idx: usize,
    types: Vec<ColumnType>,
}

impl DictReader {
    pub fn new(dict: Arc<Dict>) -> DictReader {
        DictReader {
            types: vec![
                ColumnType::new("key", dict.key_type.clone(), "the entry's key."),
                ColumnType::new("value", dict.value_type.clone(), "the entry's value."),
            ],
            list: dict.elements(),
            idx: 0usize,
        }
    }
}

impl TableStreamReader for DictReader {
    fn read(&mut self) -> CrushResult<Row> {
        if self.idx >= self.list.len() {
            return eof_error();
        }
        let (a, b) = self
            .list
            .replace(self.idx, (Value::Bool(false), Value::Bool(false)));
        self.idx += 1;
        Ok(Row::new(vec![a, b]))
    }

    fn read_timeout(&mut self, _timeout: Duration) -> CrushResult<Row> {
        self.read()
    }

    fn types(&self) -> &[ColumnType] {
        &self.types
    }
}

impl Into<Value> for Dict {
    fn into(self) -> Value {
        Value::Dict(Arc::new(self))
    }
}

impl Into<Value> for Arc<Dict> {
    fn into(self) -> Value {
        Value::Dict(self)
    }
}
