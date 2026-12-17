use arcstr::ArcStr;
use crate::lang::any_str::AnyStr;
use crate::lang::data::table::{ColumnFormat, ColumnType};
use crate::lang::data::table::Row;
use crate::lang::errors::{CrushError, CrushResult, data_error, eof_error};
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

/// What a struct is: plain data, a class or a mixin.
///
/// Only a `Data` struct may have a `class` (it is then an instance of that class), and
/// that class must be a `Class`. Classes and mixins are frozen once created (`is_frozen`).
#[derive(Clone, Debug, PartialEq)]
pub enum StructKind {
    /// `$struct.of`, row structs, and instances of a class.
    Data,
    /// A class: its members are shared by every instance. `instance_fields` are the
    /// fields every instance has as its own members; `pattern` is the class's complete
    /// type, computed once when the class is created. `declared` maps each instance
    /// field's name to its declared type, so typing or checking one field of an instance is a single hash
    /// lookup. It is derived from `instance_fields` by `StructKind::class` -- always
    /// construct a `Class` with that -- and, like the class, never changes.
    Class {
        instance_fields: Vec<ColumnType>,
        pattern: Arc<StructType>,
        declared: Arc<HashMap<AnyStr, ValueType>>,
    },
    /// A mixin: members and instance fields a class can include. `requires` names what
    /// the host class must have. `methods` names the members that are methods (declared
    /// as closure literals), which a class compiles again with `$self` bound to itself;
    /// any other member, even one holding a command, is copied as it is.
    Mixin {
        instance_fields: Vec<ColumnType>,
        requires: Vec<ColumnType>,
        methods: Vec<AnyStr>,
    },
}

impl StructKind {
    /// A `Class` kind, with its `declared` map built from `instance_fields`.
    pub fn class(instance_fields: Vec<ColumnType>, pattern: Arc<StructType>) -> StructKind {
        let mut declared = HashMap::with_capacity(instance_fields.len());
        for field in &instance_fields {
            declared.insert(field.name_any().clone(), field.cell_type.clone());
        }
        StructKind::Class {
            instance_fields,
            pattern,
            declared: Arc::new(declared),
        }
    }
}

#[derive(Clone)]
struct StructData {
    /// Only ever set on an instance (a `Data` struct), and only to a `Class` -- which
    /// itself never has one. Member lookup therefore goes at most one step: the struct's
    /// own members, then its class's.
    class: Option<Struct>,
    kind: StructKind,
    // AnyStr, not String: Struct::eq clones the whole StructData (including every
    // field name) on every comparison, and field names are very often `&'static str`
    // literals (declared via #[signature(...)]-generated struct.of calls) or get
    // compared/cloned repeatedly once a struct is built -- both cases an AnyStr clone
    // handles for free where a String clone would copy.
    lookup: OrderedMap<AnyStr, usize>,
    cells: Vec<Value>,
    /// A class's (or mixin's) default values for those of its instance fields that
    /// have one, by name. Values rather than types, so kept here, next to the members,
    /// rather than in `kind`: pup writes and reads them with the members. Always empty
    /// for a data struct.
    defaults: Vec<(AnyStr, Value)>,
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
    /// An empty data struct.
    pub fn empty() -> Struct {
        let v: Vec<(AnyStr, Value)> = Vec::new();
        Struct::new(v, None)
    }

    fn build(
        mut vec: Vec<(impl Into<AnyStr>, Value)>,
        class: Option<Struct>,
        kind: StructKind,
    ) -> Struct {
        let mut lookup = OrderedMap::new();
        let mut cells = Vec::new();
        vec.drain(..).for_each(|(key, value)| {
            lookup.insert(key.into(), cells.len());
            cells.push(value);
        });
        Struct {
            data: Arc::new(Mutex::new(StructData {
                class,
                kind,
                cells,
                lookup,
                defaults: Vec::new(),
            })),
        }
    }

    /// A data struct with the given members. `class` must be `None` or a `Class` (see
    /// `new_instance`, which reports a non-class as an error instead of panicking).
    pub fn new(vec: Vec<(impl Into<AnyStr>, Value)>, class: Option<Struct>) -> Struct {
        if let Some(c) = &class {
            assert!(
                matches!(c.kind(), StructKind::Class { .. }),
                "Struct::new: a struct's class must be a class"
            );
        }
        Struct::build(vec, class, StructKind::Data)
    }

    /// An instance of `class`: a data struct with `fields` as its own members, and the
    /// class's members reachable through its one-step `class` link.
    pub fn new_instance(fields: Vec<(AnyStr, Value)>, class: Struct) -> CrushResult<Struct> {
        match class.kind() {
            StructKind::Class { .. } => Ok(Struct::build(fields, Some(class), StructKind::Data)),
            _ => data_error("Only a class can be instantiated"),
        }
    }

    /// A (frozen) class with the given shared members. `pattern` is the class's complete
    /// type, computed by the caller once, up front.
    pub fn new_class(
        members: Vec<(impl Into<AnyStr>, Value)>,
        instance_fields: Vec<ColumnType>,
        pattern: Arc<StructType>,
    ) -> Struct {
        Struct::new_class_with_defaults(members, instance_fields, Vec::new(), pattern)
    }

    /// `new_class`, with default values for some of the instance fields, by name.
    pub fn new_class_with_defaults(
        members: Vec<(impl Into<AnyStr>, Value)>,
        instance_fields: Vec<ColumnType>,
        defaults: Vec<(AnyStr, Value)>,
        pattern: Arc<StructType>,
    ) -> Struct {
        let res = Struct::build(members, None, StructKind::class(instance_fields, pattern));
        res.data.lock().defaults = defaults;
        res
    }

    /// A class's or mixin's default values for its instance fields, by name (see
    /// `new_class_with_defaults` and `new_mixin_with_defaults`).
    pub fn field_defaults(&self) -> Vec<(AnyStr, Value)> {
        self.data.lock().defaults.clone()
    }

    /// Sets the field defaults of a class or mixin created by `empty_of_kind`, for the
    /// deserializer, which reads them with the members.
    pub(crate) fn set_field_defaults(&self, defaults: Vec<(AnyStr, Value)>) {
        self.data.lock().defaults = defaults;
    }

    /// A (frozen) mixin with the given members, contributed instance fields and
    /// requirements on its host.
    pub fn new_mixin(
        members: Vec<(impl Into<AnyStr>, Value)>,
        instance_fields: Vec<ColumnType>,
        requires: Vec<ColumnType>,
    ) -> Struct {
        Struct::new_mixin_with_defaults(members, instance_fields, Vec::new(), requires, Vec::new())
    }

    /// `new_mixin`, with default values for some of the instance fields, by name, and
    /// the names of the members that are methods.
    pub fn new_mixin_with_defaults(
        members: Vec<(impl Into<AnyStr>, Value)>,
        instance_fields: Vec<ColumnType>,
        defaults: Vec<(AnyStr, Value)>,
        requires: Vec<ColumnType>,
        methods: Vec<AnyStr>,
    ) -> Struct {
        let res = Struct::build(
            members,
            None,
            StructKind::Mixin { instance_fields, requires, methods },
        );
        res.data.lock().defaults = defaults;
        res
    }

    /// An empty struct of the given kind, for the deserializer, which fills in its
    /// members (and links its class) only after the struct is cached, since a member
    /// can refer back to it.
    pub(crate) fn empty_of_kind(kind: StructKind) -> Struct {
        Struct::build(Vec::<(AnyStr, Value)>::new(), None, kind)
    }

    /// Links an instance created by `empty_of_kind` to its class. The deserializer
    /// checks the class is a `Class` and this struct is `Data` before calling this.
    pub(crate) fn link_class(&self, class: Struct) {
        self.data.lock().class = Some(class);
    }

    pub fn kind(&self) -> StructKind {
        self.data.lock().kind.clone()
    }

    pub fn is_class(&self) -> bool {
        matches!(self.data.lock().kind, StructKind::Class { .. })
    }

    /// The class this struct is an instance of, if any.
    pub fn class(&self) -> Option<Struct> {
        self.data.lock().class.clone()
    }

    /// Classes and mixins are frozen once created.
    pub fn is_frozen(&self) -> bool {
        !matches!(self.data.lock().kind, StructKind::Data)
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
                class: None,
                kind: StructKind::Data,
                lookup,
                cells,
                defaults: Vec::new(),
            })),
        }
    }

    /// The type of this struct. For a class, its pattern, as computed when the class was
    /// created. Otherwise derived from its members: one field per member in `keys()`
    /// order (class members first, for an instance), typed by the member's current value
    /// -- except that a field an instance's class declares has its declared type, whatever
    /// it currently holds. A mixin's type also lists the instance fields it contributes.
    /// Shared: a class hands out its stored pattern itself, never a copy of it.
    pub fn struct_type(&self) -> Arc<StructType> {
        self.struct_type_guarded(&mut HashSet::new(), &mut HashMap::new(), 0)
    }

    // `path` holds the identities of the structs currently being typed. A struct that is
    // (transitively, through nested struct members) its own member contributes
    // `empty_struct()` rather than recursing forever. `memo` caches the type of every struct
    // already derived during this one derivation, so structs shared between members (a DAG)
    // are typed once; the cached type is an `Arc<StructType>`, so reusing it is O(1), and
    // every struct type derived from it shares it (which equality, compatibility and pup
    // serialization all exploit, by `Arc` address). A node reached through a cycle may be memoized with the back-edge as
    // `empty_struct()` -- the types of cyclic structures are approximate anyway. Lists and
    // dicts carry their element types as declared, so they never need to be walked here.
    fn struct_type_guarded(
        &self,
        path: &mut HashSet<u64>,
        memo: &mut HashMap<u64, Arc<StructType>>,
        depth: usize,
    ) -> Arc<StructType> {
        if let Some(t) = memo.get(&self.id()) {
            return t.clone();
        }
        let class = self.data.lock().class.clone();
        let declared = class.and_then(|c| c.declared_types());
        path.insert(self.id());
        let columns = self
            .keys()
            .into_iter()
            .map(|name| {
                if let Some(cell_type) = declared.as_ref().and_then(|d| d.get(&name)) {
                    return ColumnType::with_any(
                        name,
                        ColumnFormat::None,
                        cell_type.clone(),
                        AnyStr::Borrowed("a field of this struct."),
                    );
                }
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
        let t = Arc::new(StructType::new(columns));
        memo.insert(self.id(), t.clone());
        t
    }

    /// The type a value has to have to be compatible with this struct, as a type pattern
    /// (a parameter annotated `|$p: $point|`, `cast $x $point`): for a class, its
    /// instances' type -- its members, then its declared fields -- computed once when the
    /// class was created and handed out shared; for a mixin, the type of an instance of a
    /// class including it -- its members, then the fields it contributes; for anything
    /// else, its own type (`struct_type`).
    pub fn pattern_type(&self) -> Arc<StructType> {
        match self.kind() {
            StructKind::Class { pattern, .. } => pattern,
            StructKind::Mixin { instance_fields, .. } => {
                let mut fields = self.struct_type().fields.clone();
                fields.extend(instance_fields);
                Arc::new(StructType::new(fields))
            }
            StructKind::Data => self.struct_type(),
        }
    }

    /// The types an instance's class declares for its fields, by name: its class's
    /// `instance_fields` (which include those its mixins contribute), as a map built once
    /// when the class was created. `None` for a struct that isn't an instance of a class.
    /// Shared, not copied: fetch it once per struct, then look up each field in it.
    pub fn declared_field_types(&self) -> Option<Arc<HashMap<AnyStr, ValueType>>> {
        let class = self.data.lock().class.clone()?;
        class.declared_types()
    }

    /// For a class, its `declared` map (see `StructKind::Class`).
    fn declared_types(&self) -> Option<Arc<HashMap<AnyStr, ValueType>>> {
        match &self.data.lock().kind {
            StructKind::Class { declared, .. } => Some(declared.clone()),
            _ => None,
        }
    }

    /// The type an instance's class declares for its field `name`, if it declares one.
    pub fn declared_field_type(&self, name: &str) -> Option<ValueType> {
        self.declared_field_types()?.get(name).cloned()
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
                let class = data.class.clone();
                drop(data);
                // One step: a class never has a class of its own.
                class.and_then(|c| c.get_own(name))
            }
            Some(idx) => Some(data.cells[*idx].clone()),
        }
    }

    /// This struct's own member `name`, ignoring its class.
    fn get_own(&self, name: &str) -> Option<Value> {
        let data = self.data.lock();
        data.lookup.get(name).map(|idx| data.cells[*idx].clone())
    }

    /// The struct's field names: its class's members first, then its own, each in
    /// insertion order.
    pub fn keys(&self) -> Vec<AnyStr> {
        let mut fields = OrderedSet::new();
        if let Some(c) = self.class() {
            c.data.lock().lookup.keys().for_each(|name| {
                fields.insert(name.clone());
            });
        }
        self.data.lock().lookup.keys().for_each(|name| {
            fields.insert(name.clone());
        });
        fields.into_iter().collect()
    }

    /// The struct's members by name, in `keys()` order: its class's members first, then
    /// its own, each in insertion order. An own member shadows the class member of the
    /// same name, in the class member's position.
    pub fn map(&self) -> OrderedMap<AnyStr, Value> {
        let mut map = OrderedMap::new();
        if let Some(c) = self.class() {
            let class = c.data.lock();
            class.lookup.iter().for_each(|(name, idx)| {
                map.insert(name.clone(), class.cells[*idx].clone());
            });
        }
        let data = self.data.lock();
        data.lookup.iter().for_each(|(name, idx)| {
            map.insert(name.clone(), data.cells[*idx].clone());
        });
        map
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
                class: data.class.clone(),
                kind: data.kind.clone(),
                lookup: data.lookup.clone(),
                cells: data
                    .cells
                    .iter()
                    .map(|value| value.clone().materialize())
                    .collect::<CrushResult<Vec<_>>>()?,
                defaults: data
                    .defaults
                    .iter()
                    .map(|(name, value)| Ok((name.clone(), value.clone().materialize()?)))
                    .collect::<CrushResult<Vec<_>>>()?,
            })),
        })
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
        let class = data.class.clone();
        drop(data);
        if let Some(class) = class {
            f.write_str(" class=(")?;
            class.fmt_non_recursive(f, seen)?;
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

    fn class_with_len() -> Struct {
        Struct::new_class(
            vec![("len", Value::Integer(3))],
            vec![ColumnType::new("x", ValueType::Integer, "the x coordinate.")],
            Arc::new(StructType::new(vec![
                ColumnType::new("len", ValueType::Integer, "the length."),
                ColumnType::new("x", ValueType::Integer, "the x coordinate."),
            ])),
        )
    }

    #[test]
    fn instance_looks_up_class_members() {
        let class = class_with_len();
        let instance =
            Struct::new_instance(vec![("x".into(), Value::Integer(1))], class.clone()).unwrap();
        assert!(instance.get("len") == Some(Value::Integer(3)));
        assert!(instance.get("x") == Some(Value::Integer(1)));
        assert!(instance.get("missing").is_none());
        let keys: Vec<String> = instance.keys().iter().map(|k| k.to_string()).collect();
        assert_eq!(keys, vec!["len", "x"]);
        // `map` lists members in the same order as `keys`: class members first.
        let map_keys: Vec<String> = instance.map().keys().map(|k| k.to_string()).collect();
        assert_eq!(map_keys, keys);
        assert!(instance.class().map(|c| c.id()) == Some(class.id()));
        assert!(matches!(instance.kind(), StructKind::Data));
        assert!(!instance.is_frozen());
        assert!(class.is_frozen());
        assert!(class.class().is_none());
    }

    #[test]
    fn new_instance_requires_a_class() {
        let data = Struct::new(vec![("len", Value::Integer(3))], None);
        assert!(Struct::new_instance(vec![], data).is_err());
        let mixin = Struct::new_mixin(vec![("len", Value::Integer(3))], vec![], vec![]);
        assert!(mixin.is_frozen());
        assert!(Struct::new_instance(vec![], mixin).is_err());
    }

    #[test]
    fn class_type_is_its_members_and_its_pattern_its_instances() {
        let class = class_with_len();
        // A class's own type is its members: it has no `x`.
        let own: Vec<String> = class.struct_type().fields.iter().map(|c| c.name().to_string()).collect();
        assert_eq!(own, vec!["len"]);
        // As a pattern, it stands for its instances: the stored pattern, with `x`.
        let t = class.pattern_type();
        let names: Vec<String> = t.fields.iter().map(|c| c.name().to_string()).collect();
        assert_eq!(names, vec!["len", "x"]);
        // Handed out shared, never copied.
        assert!(Arc::ptr_eq(&t, &class.pattern_type()));
    }

    #[test]
    fn instance_struct_type_uses_declared_field_types() {
        let class = Struct::new_class(
            vec![("len", Value::Integer(3))],
            vec![ColumnType::new("next", ValueType::Any, "the next node.")],
            Arc::new(StructType::empty()),
        );
        let inner = Struct::new(vec![("a", Value::Integer(1))], None);
        let instance = Struct::new_instance(
            vec![
                ("next".into(), Value::Struct(inner)),
                ("extra".into(), Value::Integer(2)),
            ],
            class,
        )
        .unwrap();
        let t = instance.struct_type();
        let fields: Vec<(String, ValueType)> = t
            .fields
            .iter()
            .map(|c| (c.name().to_string(), c.cell_type.clone()))
            .collect();
        // `next` has its declared type, not its value's; the undeclared `len` and `extra`
        // are typed by their values.
        assert_eq!(
            fields,
            vec![
                ("len".to_string(), ValueType::Integer),
                ("next".to_string(), ValueType::Any),
                ("extra".to_string(), ValueType::Integer),
            ]
        );
    }

    #[test]
    fn mixin_type_is_its_members_and_its_pattern_adds_its_fields() {
        let mixin = Struct::new_mixin(
            vec![("len", Value::Integer(3))],
            vec![ColumnType::new("z", ValueType::Float, "the z coordinate.")],
            vec![ColumnType::new("cmp", ValueType::Command, "comparison.")],
        );
        let t = mixin.struct_type();
        assert_eq!(t.fields.len(), 1);
        assert_eq!(t.fields[0].name(), "len");
        assert_eq!(t.fields[0].cell_type, ValueType::Integer);
        let p = mixin.pattern_type();
        assert_eq!(p.fields.len(), 2);
        assert_eq!(p.fields[1].name(), "z");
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
