use arcstr::ArcStr;
use crate::lang::any_str::AnyStr;
use crate::lang::data::table::{ColumnFormat, ColumnType};
use crate::lang::data::table::Row;
use crate::lang::errors::{CrushError, CrushResult, eof_error};
use crate::lang::help::Help;
use crate::lang::pipe::TableStreamReader;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use crate::util::display_non_recursive::DisplayNonRecursive;
use crate::util::identity_arc::Identity;
use crate::util::replace::Replace;
use chrono::Duration;
use ordered_map::{OrderedMap, OrderedSet};
use types::struct_type::StructType;
use std::collections::{HashMap, HashSet};
use std::fmt::{Display, Formatter};
use std::ops::Deref;
use std::sync::Arc;
use parking_lot::Mutex;

static STRUCT_STREAM_TYPE: [ColumnType; 2] = [
    ColumnType::new("name", ValueType::String, "the field's name."),
    ColumnType::new("value", ValueType::Any, "the field's value."),
];

#[derive(Clone)]
struct StructData {
    parent: Option<Struct>,
    // AnyStr, not String: Struct::eq clones the whole StructData (including every
    // field name) on every comparison, and field names are very often `&'static str`
    // literals (declared via #[signature(...)]-generated struct.of calls) or get
    // compared/cloned repeatedly once a struct is built -- both cases an AnyStr clone
    // handles for free where a String clone would copy.
    lookup: OrderedMap<AnyStr, usize>,
    cells: Vec<Value>,
}

#[derive(Clone)]
pub struct Struct {
    data: Arc<Mutex<StructData>>,
}

impl Identity for Struct {
    fn id(&self) -> u64 {
        self.data.id()
    }
}

impl PartialEq for Struct {
    fn eq(&self, other: &Self) -> bool {
        if self.id() == other.id() {
            return true;
        }
        let us = self.data.lock().clone();
        let them = other.data.lock().clone();
        if us.cells.len() != them.cells.len() {
            return false;
        }
        for (v1, v2) in us.cells.iter().zip(them.cells.iter()) {
            if !v1.eq(v2) {
                return false;
            }
        }
        for (name, idx) in us.lookup.iter() {
            match them.lookup.get(name) {
                None => return false,
                Some(idx2) => {
                    if !idx.eq(idx2) {
                        return false;
                    }
                }
            }
        }
        true
    }
}

/// How many levels of nested struct members `Struct::struct_type` derives before it
/// approximates the rest as `empty_struct()`.
const MAX_TYPE_DEPTH: usize = 100;

impl Struct {
    pub fn empty(parent: Option<Struct>) -> Struct {
        let v: Vec<(AnyStr, Value)> = Vec::new();
        Struct::new(v, parent)
    }

    pub fn new(mut vec: Vec<(impl Into<AnyStr>, Value)>, parent: Option<Struct>) -> Struct {
        let mut lookup = OrderedMap::new();
        let mut cells = Vec::new();
        vec.drain(..).for_each(|(key, value)| {
            lookup.insert(key.into(), cells.len());
            cells.push(value);
        });
        Struct {
            data: Arc::new(Mutex::new(StructData {
                parent,
                cells,
                lookup,
            })),
        }
    }

    pub fn from_vec(mut values: Vec<Value>, types: Vec<ColumnType>) -> Struct {
        let mut lookup = OrderedMap::new();
        let mut cells = Vec::new();

        values.drain(..).zip(types).for_each(|(value, column)| {
            lookup.insert(column.name_any().clone(), cells.len());
            cells.push(value);
        });
        Struct {
            data: Arc::new(Mutex::new(StructData {
                parent: None,
                lookup,
                cells,
            })),
        }
    }

    /// The type of this struct, derived from its members: one field per member in `keys()`
    /// order, typed by the member's current value.
    pub fn struct_type(&self) -> StructType {
        self.struct_type_guarded(&mut HashSet::new(), &mut HashMap::new(), 0)
    }

    // `path` holds the identities of the structs currently being typed. A struct that is
    // (transitively, through nested struct members) its own member contributes
    // `empty_struct()` rather than recursing forever. `memo` caches the type of every struct
    // already derived during this one derivation, so structs shared between members (a DAG)
    // are typed once; the cached `StructType` shares its fields by `Arc`, so reusing it is
    // O(1). A node reached through a cycle may be memoized with the back-edge as
    // `empty_struct()` -- the types of cyclic structures are approximate anyway. Lists and
    // dicts carry their element types as declared, so they never need to be walked here.
    fn struct_type_guarded(
        &self,
        path: &mut HashSet<u64>,
        memo: &mut HashMap<u64, StructType>,
        depth: usize,
    ) -> StructType {
        if let Some(t) = memo.get(&self.id()) {
            return t.clone();
        }
        path.insert(self.id());
        let columns = self
            .keys()
            .into_iter()
            .map(|name| {
                let value = self.get(&name).unwrap_or(Value::Empty);
                let cell_type = match &value {
                    Value::Struct(inner) if path.contains(&inner.id()) => ValueType::empty_struct(),
                    // Past this depth the type is approximated, like a cycle, so that
                    // deriving the type of an arbitrarily deep struct can't overflow the stack.
                    Value::Struct(_) if depth >= MAX_TYPE_DEPTH => ValueType::empty_struct(),
                    Value::Struct(inner) => {
                        ValueType::Struct(inner.struct_type_guarded(path, memo, depth + 1))
                    }
                    other => other.value_type(),
                };
                ColumnType::with_any(
                    name,
                    ColumnFormat::None,
                    cell_type,
                    AnyStr::Borrowed("a field of this struct."),
                )
            })
            .collect();
        path.remove(&self.id());
        let t = StructType::new(columns);
        memo.insert(self.id(), t.clone());
        t
    }

    pub fn local_signature(&self) -> Vec<ColumnType> {
        let mut res = Vec::new();
        let data = self.data.lock();
        let reverse_lookup = Self::reverse_lookup(&data);
        for (idx, value) in data.cells.iter().enumerate() {
            res.push(ColumnType::with_any(
                (*reverse_lookup.get(&idx).unwrap()).clone(),
                ColumnFormat::None,
                value.value_type(),
                AnyStr::Borrowed("a field of this struct."),
            ));
        }
        res
    }

    pub fn local_elements(&self) -> Vec<(AnyStr, Value)> {
        let data = self.data.lock();
        let reverse_lookup = Self::reverse_lookup(&data);
        data.cells
            .iter()
            .enumerate()
            .map(|(idx, v)| (reverse_lookup[&idx].clone(), v.clone()))
            .collect()
    }

    /// Shared by `local_signature`/`local_elements`: both need the same reverse
    /// mapping from cell index back to field name that `data.lookup` stores the
    /// other way around (field name -> index) -- previously built twice, identically.
    fn reverse_lookup(data: &StructData) -> OrderedMap<usize, &AnyStr> {
        let mut reverse_lookup = OrderedMap::new();
        for (key, value) in &data.lookup {
            reverse_lookup.insert(*value, key);
        }
        reverse_lookup
    }

    pub fn to_row(&self) -> Row {
        Row::new(self.data.lock().cells.clone())
    }

    pub fn get(&self, name: &str) -> Option<Value> {
        let data = self.data.lock();
        match data.lookup.get(name) {
            None => {
                let p = data.parent.clone();
                drop(data);
                match p {
                    None => None,
                    Some(parent) => parent.get(name),
                }
            }
            Some(idx) => Some(data.cells[*idx].clone()),
        }
    }

    /// The struct's field names: the parent's first, then its own, each in insertion order.
    pub fn keys(&self) -> Vec<AnyStr> {
        let mut fields = OrderedSet::new();
        self.fill_keys(&mut fields);
        fields.into_iter().collect()
    }

    fn fill_keys(&self, dest: &mut OrderedSet<AnyStr>) {
        let data = self.data.lock();
        let parent = data.parent.clone();
        let own: Vec<AnyStr> = data.lookup.keys().cloned().collect();
        drop(data);
        if let Some(p) = parent {
            p.fill_keys(dest);
        }
        own.into_iter().for_each(|name| {
            dest.insert(name);
        });
    }

    pub fn map(&self) -> OrderedMap<AnyStr, Value> {
        let mut map = OrderedMap::new();
        self.fill_map(&mut map);
        map
    }

    fn fill_map(&self, dest: &mut OrderedMap<AnyStr, Value>) {
        let data = self.data.lock();
        data.lookup.iter().for_each(|(name, idx)| {
            if !dest.contains_key(name) {
                dest.insert(name.clone(), data.cells[*idx].clone());
            }
        });
        let parent = data.parent.clone();
        drop(data);
        if let Some(p) = parent {
            p.fill_map(dest);
        }
    }

    pub fn set(&self, name: &str, value: Value) -> Option<Value> {
        let mut data = self.data.lock();
        match data.lookup.get(name).cloned() {
            None => {
                let idx = data.lookup.len();
                data.lookup.insert(AnyStr::Owned(ArcStr::from(name)), idx);
                data.cells.push(value);
                None
            }
            Some(idx) => Some(data.cells.replace(idx, value)),
        }
    }

    pub fn materialize(&self) -> CrushResult<Struct> {
        let data = self.data.lock();
        Ok(Struct {
            data: Arc::new(Mutex::new(StructData {
                parent: data.parent.clone(),
                lookup: data.lookup.clone(),
                cells: data
                    .cells
                    .iter()
                    .map(|value| value.clone().materialize())
                    .collect::<CrushResult<Vec<_>>>()?,
            })),
        })
    }

    pub fn set_parent(&self, parent: Option<Struct>) {
        self.data.lock().parent = parent;
    }

    pub fn parent(&self) -> Option<Struct> {
        self.data.lock().parent.clone()
    }
}

impl DisplayNonRecursive for Struct {
    fn fmt_non_recursive(
        &self,
        f: &mut Formatter<'_>,
        seen: &mut HashSet<u64>,
    ) -> std::fmt::Result {
        if seen.contains(&self.id()) {
            return f.write_str("...");
        }
        seen.insert(self.id());

        let elements = self.local_elements();
        let data = self.data.lock();

        f.write_str("$struct.of")?;
        if let Some(parent) = data.parent.clone() {
            drop(data);
            f.write_str(" parent=(")?;
            parent.fmt_non_recursive(f, seen)?;
            f.write_str(")")?;
        }

        for (name, value) in elements.iter() {
            f.write_str(" ")?;
            name.fmt(f)?;
            f.write_str("=(")?;
            value.fmt_non_recursive(f, seen)?;
            f.write_str(")")?;
        }
        Ok(())
    }
}

impl Display for Struct {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.fmt_from_root(f)
    }
}

fn format_help(s: impl Into<String>, is_example: bool) -> String {
    if is_example {
        format!("    {}", s.into())
    } else {
        s.into()
    }
}

fn extract_help(value: Value, res: &mut Vec<String>, is_example: bool) {
    match value {
        Value::String(s) => res.push(format_help(s.deref(), is_example)),
        Value::List(l) => {
            for v in l.iter() {
                match v {
                    Value::String(s) => res.push(format_help(s.deref(), is_example)),
                    _ => res.push("<Invalid help item>".to_string()),
                }
            }
        }
        _ => res.push("<Invalid help item>".to_string()),
    }
}

impl Help for Struct {
    fn signature(&self) -> String {
        match (self.get("__call__"), self.get("__signature__")) {
            (Some(Value::Command(command)), _) => command.signature(),
            (_, Some(Value::String(str))) => str.to_string(),
            _ => "A mapping from name to value".to_string(),
        }
    }

    fn short_help(&self) -> String {
        match (self.get("__call__"), self.get("__short_help__")) {
            (Some(Value::Command(command)), _) => command.short_help(),
            (_, Some(Value::String(str))) => str.to_string(),
            _ => "A mapping from name to value".to_string(),
        }
    }

    fn long_help(&self) -> Option<String> {
        if let Some(Value::Command(command)) =  self.get("__call__") {
            return command.long_help();
        }

        let mut res = Vec::new();

        if let Some(l) = self.get("__long_help__") {
            extract_help(l, &mut res, false)
        }

        let mut v = self.map().drain().collect::<Vec<_>>();
        if !v.is_empty() {
            if !res.is_empty() {
                res.push("".to_string());
            }

            res.push("This struct has the following fields:".to_string());

            v.sort_by(|a, b| a.0.cmp(&b.0));

            for el in v {
                res.push(format!("* `{}` {}", el.0, el.1.short_help()));
            }
        }

        if let Some(l) = self.get("__example__") {
            res.push("# Examples".to_string());
            extract_help(l, &mut res, true)
        }

        Some(res.join("\n"))
    }
}

pub struct StructReader {
    idx: usize,
    rows: Vec<(AnyStr, Value)>,
}

impl StructReader {
    pub fn new(s: Struct) -> StructReader {
        StructReader {
            idx: 0,
            rows: s.map().drain().collect(),
        }
    }
}

impl TableStreamReader for StructReader {
    fn read(&mut self) -> Result<Row, CrushError> {
        if self.idx >= self.rows.len() {
            return eof_error();
        }
        self.idx += 1;
        let (k, v) = self
            .rows
            .replace(self.idx - 1, (AnyStr::Borrowed(""), Value::Empty));
        Ok(Row::new(vec![Value::from(k), v]))
    }

    fn read_timeout(&mut self, _timeout: Duration) -> CrushResult<Row> {
        self.read()
    }

    fn types(&self) -> &[ColumnType] {
        &STRUCT_STREAM_TYPE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_list_parent_members_before_own() {
        let parent = Struct::new(
            vec![("p1", Value::Empty), ("p2", Value::Empty)],
            None,
        );
        let child = Struct::new(
            vec![("c1", Value::Empty), ("p1", Value::Empty)],
            Some(parent),
        );
        let keys: Vec<String> = child.keys().iter().map(|k| k.to_string()).collect();
        assert_eq!(keys, vec!["p1", "p2", "c1"]);
    }

    fn names(t: &ValueType) -> Vec<(String, ValueType)> {
        match t {
            ValueType::Struct(st) => st
                .fields
                .iter()
                .map(|c| (c.name().to_string(), c.cell_type.clone()))
                .collect(),
            _ => panic!("not a struct type"),
        }
    }

    #[test]
    fn struct_value_type_lists_members() {
        let s = Struct::new(
            vec![("a", Value::Integer(1)), ("b", Value::from("x"))],
            None,
        );
        assert_eq!(
            names(&Value::Struct(s).value_type()),
            vec![
                ("a".to_string(), ValueType::Integer),
                ("b".to_string(), ValueType::String)
            ]
        );
    }

    #[test]
    fn self_referential_struct_type_terminates() {
        let s = Struct::new(vec![("a", Value::Integer(1))], None);
        let l = crate::lang::data::list::List::new(
            ValueType::empty_struct(),
            vec![Value::Struct(s.clone())],
        );
        s.set("me", l.into());
        s.set("direct", Value::Struct(s.clone()));
        let t = names(&Value::Struct(s).value_type());
        assert_eq!(t[1].1, ValueType::List(Box::new(ValueType::empty_struct())));
        assert_eq!(t[2].1, ValueType::empty_struct());
    }

    #[test]
    fn shared_dag_type_derivation_is_linear() {
        let mut n = Struct::new(vec![("leaf", Value::Integer(1))], None);
        for _ in 0..64 {
            n = Struct::new(
                vec![("x", Value::Struct(n.clone())), ("y", Value::Struct(n))],
                None,
            );
        }
        let t = Value::Struct(n).value_type();
        let fields = names(&t);
        assert_eq!(fields.len(), 2);
        assert_eq!(fields[0].0, "x");
        assert_eq!(fields[0].1, fields[1].1);
        match &fields[0].1 {
            ValueType::Struct(inner) => assert_eq!(inner.fields[0].name(), "x"),
            _ => panic!("expected a struct type"),
        }
    }

    fn dag(levels: usize, leaf: Value) -> Struct {
        let mut n = Struct::new(vec![("leaf", leaf)], None);
        for _ in 0..levels {
            n = Struct::new(
                vec![("x", Value::Struct(n.clone())), ("y", Value::Struct(n))],
                None,
            );
        }
        n
    }

    #[test]
    fn independently_derived_dag_types_compare_in_linear_time() {
        let a = Value::Struct(dag(64, Value::Integer(1))).value_type();
        let b = Value::Struct(dag(64, Value::Integer(2))).value_type();
        let c = Value::Struct(dag(64, Value::Float(1.0))).value_type();
        assert!(a == b);
        assert!(a.is_compatible_with(&b));
        assert!(a.may_accept(&b));
        assert!(a != c);
        assert!(!a.is_compatible_with(&c));
        assert!(!a.may_accept(&c));
    }
}
