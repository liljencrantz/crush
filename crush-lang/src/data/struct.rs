use arcstr::ArcStr;
use crate::lang::any_str::AnyStr;
use crate::lang::data::table::{ColumnFormat, ColumnType};
use crate::lang::data::table::Row;
use crate::lang::errors::{CrushError, CrushResult, data_error, eof_error};
use crate::lang::help::Help;
use crate::lang::pipe::TableStreamReader;
use crate::lang::value::Value;
use crate::lang::value::materialize::{MaterializeError, MaterializeResult, Materializer};
use crate::lang::value::ValueType;
use crate::lang::value::value_type::{ValueTypeExt, with_is_memo};
use crate::util::display_non_recursive::DisplayNonRecursive;
use crate::util::identity_arc::Identity;
use crate::util::replace::Replace;
use crate::util::repr::Repr;
use chrono::Duration;
use ordered_map::OrderedMap;
use types::struct_type::StructType;
use std::collections::{HashMap, HashSet};
use std::fmt::{Display, Formatter};
use std::ops::Deref;
use std::sync::{Arc, OnceLock};
use parking_lot::Mutex;

static STRUCT_STREAM_TYPE: [ColumnType; 2] = [
    ColumnType::new("name", ValueType::String, "the field's name."),
    ColumnType::new("value", ValueType::Any, "the field's value."),
];

/// What a struct is. Only a tag: the data of each kind lives in its own shape (see
/// `Shape`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StructKind {
    /// `$struct.of` and row structs: a growable, locked set of members.
    Data,
    /// An instance of a class: the class's declared fields, and nothing else, as its own
    /// members, and the class's members through it.
    Instance,
    /// A class: immutable members shared by every instance, and the fields every instance
    /// has.
    Class,
    /// A mixin: immutable members and fields a class can include.
    Mixin,
}

/// An immutable list of named values, with a name -> position map built once. The
/// members of a class or mixin.
pub struct Members {
    entries: Vec<(AnyStr, Value)>,
    index: HashMap<AnyStr, usize>,
}

impl Members {
    /// The members `entries`, in order. A name given twice keeps its first position and
    /// its last value.
    fn new(entries: Vec<(AnyStr, Value)>) -> Members {
        let mut res = Members {
            entries: Vec::with_capacity(entries.len()),
            index: HashMap::with_capacity(entries.len()),
        };
        for (name, value) in entries {
            match res.index.get(&name) {
                Some(idx) => res.entries[*idx].1 = value,
                None => {
                    res.index.insert(name.clone(), res.entries.len());
                    res.entries.push((name, value));
                }
            }
        }
        res
    }

    pub fn get(&self, name: &str) -> Option<&Value> {
        self.index.get(name).map(|idx| &self.entries[*idx].1)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.index.contains_key(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &(AnyStr, Value)> {
        self.entries.iter()
    }

    pub fn names(&self) -> impl Iterator<Item = &AnyStr> {
        self.entries.iter().map(|(name, _)| name)
    }
}

/// A mixin's pattern: its members, by the types they have, then its instance fields.
fn mixin_pattern(members: &Members, instance_fields: &[ColumnType]) -> Arc<StructType> {
    Arc::new(StructType::new(
        members
            .iter()
            .map(|(name, value)| field_column(name.clone(), value.value_type()))
            .chain(instance_fields.iter().cloned())
            .collect(),
    ))
}

/// Fails unless `pattern` has the shape of a class's or mixin's pattern: one field per
/// member, named as it and in order, then exactly `instance_fields`.
fn check_pattern_shape(
    pattern: &StructType,
    members: &Members,
    instance_fields: &[ColumnType],
    what: &str,
) -> CrushResult<()> {
    let member_count = members.entries.len();
    if pattern.fields.len() != member_count + instance_fields.len()
        || !pattern.fields[..member_count]
            .iter()
            .zip(members.names())
            .all(|(column, name)| column.name() == name.as_ref())
        || pattern.fields[member_count..] != instance_fields[..]
    {
        return data_error(format!("A {}'s pattern must be its members, then its instance fields", what));
    }
    Ok(())
}

/// The position of each of `fields` by name. Fails on a name declared twice, or one
/// `members` also has: a class's (or mixin's) pattern lists both, and an instance's
/// members are its class's members and its fields, side by side.
fn field_index(fields: &[ColumnType], members: &Members, what: &str) -> CrushResult<HashMap<AnyStr, usize>> {
    let mut index = HashMap::with_capacity(fields.len());
    for (idx, field) in fields.iter().enumerate() {
        if members.contains(field.name()) {
            return data_error(format!(
                "A {} can't have both a member and an instance field named `{}`",
                what,
                field.name()
            ));
        }
        if index.insert(field.name_any().clone(), idx).is_some() {
            return data_error(format!(
                "A {} can't declare the instance field `{}` twice",
                what,
                field.name()
            ));
        }
    }
    Ok(index)
}

/// Why `values` can't be stored in `fields` (see `ValueTypeExt::stores`), in order, if
/// they can't.
fn fields_mismatch(fields: &[ColumnType], values: &[Value]) -> Option<String> {
    fields.iter().zip(values).find_map(|(field, value)| {
        field
            .cell_type
            .store_mismatch(value)
            .map(|reason| format!("field `{}`: {}", field.name(), reason))
    })
}

/// Why `defaults` can't be stored in the fields `field` finds by name (see
/// `ValueTypeExt::stores`), if they can't, or are for a field it doesn't find.
fn defaults_mismatch<'a>(
    defaults: &[(AnyStr, Value)],
    field: impl Fn(&str) -> Option<&'a ColumnType>,
) -> Option<String> {
    defaults.iter().find_map(|(name, value)| match field(name) {
        None => Some(format!("default for `{}`, which isn't one of its instance fields", name)),
        Some(f) => f
            .cell_type
            .store_mismatch(value)
            .map(|reason| format!("default for field `{}`: {}", name, reason)),
    })
}

/// A class. Immutable, and so never locked: everything is built before the `Arc` holding
/// it is created, and nothing can change it afterwards.
pub struct ClassData {
    members: Members,
    /// The fields every instance has as its own members, in declaration order (those
    /// its mixins contribute first). An instance holds its values in this order.
    instance_fields: Vec<ColumnType>,
    /// The position of each of `instance_fields`, by name.
    field_index: HashMap<AnyStr, usize>,
    /// Default values of those instance fields that have one, by name.
    defaults: Vec<(AnyStr, Value)>,
    /// The type of the class's instances, its pattern: its members, then its fields.
    pattern: Arc<StructType>,
    /// The name of the first variable the class was declared to, if it has been (see
    /// `Struct::propose_name`). Written once, and read without a lock.
    name: OnceLock<AnyStr>,
}

impl ClassData {
    pub fn name(&self) -> Option<&AnyStr> {
        self.name.get()
    }

    pub fn members(&self) -> &Members {
        &self.members
    }

    pub fn instance_fields(&self) -> &[ColumnType] {
        &self.instance_fields
    }

    /// The position (in `instance_fields`, and in an instance's values) and declared
    /// type of the field `name`: one hash lookup.
    pub fn field(&self, name: &str) -> Option<(usize, &ColumnType)> {
        self.field_index
            .get(name)
            .map(|idx| (*idx, &self.instance_fields[*idx]))
    }

    pub fn defaults(&self) -> &[(AnyStr, Value)] {
        &self.defaults
    }

    pub fn pattern(&self) -> &Arc<StructType> {
        &self.pattern
    }
}

/// A mixin. Immutable and never locked, like `ClassData`.
pub struct MixinData {
    members: Members,
    instance_fields: Vec<ColumnType>,
    /// What a class including the mixin must have.
    requires: Vec<ColumnType>,
    defaults: Vec<(AnyStr, Value)>,
    /// The members that are methods (declared as closure literals), which a class
    /// compiles again with `$self` bound to itself. Any other member, even one holding
    /// a command, is copied as it is.
    methods: Vec<AnyStr>,
    /// The mixin as a type pattern: the type of an instance of a class including it, its
    /// members then the fields it contributes.
    pattern: Arc<StructType>,
    /// The name of the first variable the mixin was declared to, as `ClassData::name`.
    name: OnceLock<AnyStr>,
}

impl MixinData {
    pub fn name(&self) -> Option<&AnyStr> {
        self.name.get()
    }

    pub fn members(&self) -> &Members {
        &self.members
    }

    pub fn instance_fields(&self) -> &[ColumnType] {
        &self.instance_fields
    }

    pub fn requires(&self) -> &[ColumnType] {
        &self.requires
    }

    pub fn defaults(&self) -> &[(AnyStr, Value)] {
        &self.defaults
    }

    pub fn methods(&self) -> &[AnyStr] {
        &self.methods
    }

    pub fn pattern(&self) -> &Arc<StructType> {
        &self.pattern
    }
}

/// An instance: its class, and the values of the class's `instance_fields`, in that
/// order. No name map of its own: a field's position is looked up in its class.
struct InstanceData {
    class: Arc<ClassData>,
    values: Mutex<Vec<Value>>,
}

/// A data struct: members by name, which can be added to.
struct DataStruct {
    // AnyStr, not String: field names are very often `&'static str` literals (declared
    // via #[signature(...)]-generated struct.of calls), which an AnyStr clone copies for
    // free.
    lookup: OrderedMap<AnyStr, usize>,
    cells: Vec<Value>,
}

/// The representation of a struct. Every `Arc` here is one level deep, and every shape
/// holds at most one lock: a data struct's and an instance's values are behind one
/// `Mutex` each, and classes and mixins are immutable and never locked. No operation
/// holds a struct's lock while it takes another's, or while it calls out to anything
/// that might (values are cloned out first).
#[derive(Clone)]
enum Shape {
    Data(Arc<Mutex<DataStruct>>),
    Instance(Arc<InstanceData>),
    Class(Arc<ClassData>),
    Mixin(Arc<MixinData>),
}

#[derive(Clone)]
pub struct Struct {
    shape: Shape,
}

impl Identity for Struct {
    fn id(&self) -> u64 {
        match &self.shape {
            Shape::Data(d) => d.id(),
            Shape::Instance(i) => i.id(),
            Shape::Class(c) => c.id(),
            Shape::Mixin(m) => m.id(),
        }
    }
}

impl PartialEq for Struct {
    /// Two structs are equal if their own members are, by name, value and order. Each
    /// side is snapshotted under its own lock, never both at once.
    fn eq(&self, other: &Self) -> bool {
        if self.id() == other.id() {
            return true;
        }
        let us = self.local_elements();
        let them = other.local_elements();
        us.len() == them.len()
            && us
                .iter()
                .zip(them.iter())
                .all(|((n1, v1), (n2, v2))| n1 == n2 && v1 == v2)
    }
}

/// How many levels of nested struct members `Struct::struct_type` derives before it
/// approximates the rest as `empty_struct()`.
const MAX_TYPE_DEPTH: usize = 100;

fn field_column(name: AnyStr, cell_type: ValueType) -> ColumnType {
    ColumnType::with_any(
        name,
        ColumnFormat::None,
        cell_type,
        AnyStr::Borrowed("a field of this struct."),
    )
}

impl Struct {
    /// An empty data struct.
    pub fn empty() -> Struct {
        Struct::data(Vec::<(AnyStr, Value)>::new())
    }

    fn data(vec: Vec<(impl Into<AnyStr>, Value)>) -> Struct {
        let mut lookup = OrderedMap::new();
        let mut cells: Vec<Value> = Vec::with_capacity(vec.len());
        for (key, value) in vec {
            let key = key.into();
            match lookup.get(&key) {
                Some(idx) => cells[*idx] = value,
                None => {
                    lookup.insert(key, cells.len());
                    cells.push(value);
                }
            }
        }
        Struct {
            shape: Shape::Data(Arc::new(Mutex::new(DataStruct { lookup, cells }))),
        }
    }

    /// A data struct with the given members or, given a class, an instance of it with
    /// the given fields. Panics if `class` isn't a class or the fields aren't exactly its
    /// declared ones: for trusted callers that know they are, such as tests (see
    /// `new_instance`, which reports either as an error instead).
    pub fn new(vec: Vec<(impl Into<AnyStr>, Value)>, class: Option<Struct>) -> Struct {
        match class {
            None => Struct::data(vec),
            Some(class) => Struct::new_instance(
                vec.into_iter().map(|(k, v)| (k.into(), v)).collect(),
                class,
            )
            .expect("Struct::new: not a valid instance of the class"),
        }
    }

    /// An instance of `class` whose fields are `fields`: every field the class declares,
    /// each exactly once, in any order, and no other.
    pub fn new_instance(fields: Vec<(AnyStr, Value)>, class: Struct) -> CrushResult<Struct> {
        let Shape::Class(class) = class.shape else {
            return data_error("Only a class can be instantiated");
        };
        let mut values: Vec<Option<Value>> = vec![None; class.instance_fields.len()];
        for (name, value) in fields {
            match class.field(&name) {
                None => return data_error(format!("`{}` isn't a field of the class", name)),
                Some((idx, _)) => {
                    if values[idx].replace(value).is_some() {
                        return data_error(format!("The field `{}` is given twice", name));
                    }
                }
            }
        }
        let values = values
            .into_iter()
            .zip(class.instance_fields.iter())
            .map(|(value, field)| match value {
                Some(value) => Ok(value),
                None => data_error(format!("The field `{}` is missing", field.name())),
            })
            .collect::<CrushResult<Vec<_>>>()?;
        if let Some(reason) = with_is_memo(|| fields_mismatch(&class.instance_fields, &values)) {
            return data_error(format!("Not a valid instance of the class: {}", reason));
        }
        Ok(Struct::instance_with_values(class, values))
    }

    /// An instance of `class` holding `values`, in the order of its `instance_fields`,
    /// unchecked: for tests that need an instance the checked constructors refuse.
    #[cfg(test)]
    pub(crate) fn new_instance_unchecked(values: Vec<Value>, class: &Struct) -> Struct {
        let Shape::Class(class) = &class.shape else {
            panic!("not a class");
        };
        assert_eq!(values.len(), class.instance_fields.len());
        Struct::instance_with_values(class.clone(), values)
    }

    /// An instance of `class` holding `values`, in the order of its `instance_fields`.
    fn instance_with_values(class: Arc<ClassData>, values: Vec<Value>) -> Struct {
        Struct {
            shape: Shape::Instance(Arc::new(InstanceData {
                class,
                values: Mutex::new(values),
            })),
        }
    }

    /// An instance of the class `class` whose fields are all empty, for the
    /// deserializer, which fills them in (with `set`) only after the instance is cached,
    /// since a field can refer back to it. `None` if `class` isn't a class.
    pub(crate) fn unfilled_instance(class: &Struct) -> Option<Struct> {
        match &class.shape {
            Shape::Class(c) => Some(Struct::instance_with_values(
                c.clone(),
                vec![Value::Empty; c.instance_fields.len()],
            )),
            _ => None,
        }
    }

    /// A class with the given shared members and instance fields. Its pattern, the type
    /// of its instances, is its members typed by their values, then its fields.
    pub fn new_class(
        members: Vec<(impl Into<AnyStr>, Value)>,
        instance_fields: Vec<ColumnType>,
    ) -> CrushResult<Struct> {
        let members: Vec<(AnyStr, Value)> = members.into_iter().map(|(k, v)| (k.into(), v)).collect();
        let pattern = Arc::new(StructType::new(
            Members::new(members.clone())
                .iter()
                .map(|(name, value)| field_column(name.clone(), value.value_type()))
                .chain(instance_fields.iter().cloned())
                .collect(),
        ));
        Struct::new_class_with_defaults(members, instance_fields, Vec::new(), pattern)
    }

    /// A class with default values for some of the instance fields, by name, and
    /// `pattern`, the type of its instances, computed by the caller: one field per
    /// member, in order, then exactly `instance_fields`. Every instance's type is that
    /// one shared `Arc`, so a pattern that doesn't have that shape is rejected, as is a
    /// member that isn't of the type the pattern gives it, or a default that isn't of
    /// its field's type, or for a field the class doesn't declare. Also fails if a field
    /// is declared twice, or shares its name with a member.
    pub fn new_class_with_defaults(
        members: Vec<(impl Into<AnyStr>, Value)>,
        instance_fields: Vec<ColumnType>,
        defaults: Vec<(AnyStr, Value)>,
        pattern: Arc<StructType>,
    ) -> CrushResult<Struct> {
        let class = Struct::new_class_unchecked(members, instance_fields, defaults, pattern)?;
        match class.type_mismatch() {
            Some(reason) => data_error(format!("Not a valid class: {}", reason)),
            None => Ok(class),
        }
    }

    /// `new_class_with_defaults`, without checking the types of the members and
    /// defaults, for the deserializer: it creates a class before the contents of the
    /// mutable values its members hold are read, so it checks every class it read with
    /// `type_mismatch` once the whole value is (see `DeserializationState::validate`).
    pub(crate) fn new_class_unchecked(
        members: Vec<(impl Into<AnyStr>, Value)>,
        instance_fields: Vec<ColumnType>,
        defaults: Vec<(AnyStr, Value)>,
        pattern: Arc<StructType>,
    ) -> CrushResult<Struct> {
        let members = Members::new(members.into_iter().map(|(k, v)| (k.into(), v)).collect());
        let field_index = field_index(&instance_fields, &members, "class")?;
        check_pattern_shape(&pattern, &members, &instance_fields, "class")?;
        Ok(Struct {
            shape: Shape::Class(Arc::new(ClassData {
                members,
                instance_fields,
                field_index,
                defaults,
                pattern,
                name: OnceLock::new(),
            })),
        })
    }

    /// A mixin with the given members, contributed instance fields and requirements on
    /// its host.
    pub fn new_mixin(
        members: Vec<(impl Into<AnyStr>, Value)>,
        instance_fields: Vec<ColumnType>,
        requires: Vec<ColumnType>,
    ) -> CrushResult<Struct> {
        Struct::new_mixin_with_defaults(members, instance_fields, Vec::new(), requires, Vec::new())
    }

    /// `new_mixin`, with default values for some of the instance fields, by name, and
    /// the names of the members that are methods. Fails if a field is declared twice, or
    /// shares its name with a member, or if a default isn't of its field's type, or is
    /// for a field the mixin doesn't contribute.
    pub fn new_mixin_with_defaults(
        members: Vec<(impl Into<AnyStr>, Value)>,
        instance_fields: Vec<ColumnType>,
        defaults: Vec<(AnyStr, Value)>,
        requires: Vec<ColumnType>,
        methods: Vec<AnyStr>,
    ) -> CrushResult<Struct> {
        let mixin = Struct::new_mixin_unchecked(members, instance_fields, defaults, requires, methods, None)?;
        match mixin.type_mismatch() {
            Some(reason) => data_error(format!("Not a valid mixin: {}", reason)),
            None => Ok(mixin),
        }
    }

    /// `new_mixin_with_defaults`, without checking the types of the members and
    /// defaults, for the deserializer (see `new_class_unchecked`). The deserializer
    /// passes the `pattern` the mixin was written with, which must have a class
    /// pattern's shape: a mixin's pattern is otherwise computed from its members' types,
    /// and while a mixin is read the data structs its members hold are still unfilled,
    /// so their types aren't known yet.
    pub(crate) fn new_mixin_unchecked(
        members: Vec<(impl Into<AnyStr>, Value)>,
        instance_fields: Vec<ColumnType>,
        defaults: Vec<(AnyStr, Value)>,
        requires: Vec<ColumnType>,
        methods: Vec<AnyStr>,
        pattern: Option<Arc<StructType>>,
    ) -> CrushResult<Struct> {
        let members = Members::new(members.into_iter().map(|(k, v)| (k.into(), v)).collect());
        field_index(&instance_fields, &members, "mixin")?;
        let pattern = match pattern {
            Some(pattern) => {
                check_pattern_shape(&pattern, &members, &instance_fields, "mixin")?;
                pattern
            }
            None => mixin_pattern(&members, &instance_fields),
        };
        Ok(Struct {
            shape: Shape::Mixin(Arc::new(MixinData {
                members,
                instance_fields,
                requires,
                defaults,
                methods,
                pattern,
                name: OnceLock::new(),
            })),
        })
    }

    /// Why this struct doesn't hold values of the types it declares, or `None` if it
    /// does: a class's members must be of the types its pattern gives them, an
    /// instance's fields of the types its class declares, and a class's or mixin's
    /// defaults of the types of their fields (which it must declare). A data struct
    /// declares no types. A mixin's members must be of the types its pattern gives
    /// them, too: computed from them, it always does, but one read from pup is the
    /// pattern it was written with. Each is held for as long as the struct is, so each is checked
    /// by `ValueTypeExt::stores`: a list or dict by the element types it declares, not
    /// by its current contents.
    ///
    /// Looks at this struct only, not at the structs its values hold (except as far as
    /// checking a value against a struct type does), and takes at most one lock at a
    /// time: an instance's values are cloned out of its lock before they are checked.
    /// Every check runs in one `with_is_memo`, so does a caller's enclosing one.
    pub fn type_mismatch(&self) -> Option<String> {
        with_is_memo(|| match &self.shape {
            Shape::Data(_) => None,
            Shape::Instance(i) => {
                let values = i.values.lock().clone();
                fields_mismatch(&i.class.instance_fields, &values)
                    .map(|reason| format!("an instance's {}", reason))
            }
            Shape::Class(c) => c
                .members
                .iter()
                .zip(c.pattern.fields.iter())
                .find_map(|((name, value), column)| {
                    column
                        .cell_type
                        .store_mismatch(value)
                        .map(|reason| format!("the class's member `{}`: {}", name, reason))
                })
                .or_else(|| {
                    defaults_mismatch(&c.defaults, |name| c.field(name).map(|(_, f)| f))
                        .map(|reason| format!("the class's {}", reason))
                }),
            Shape::Mixin(m) => {
                let fields: HashMap<&str, &ColumnType> =
                    m.instance_fields.iter().map(|f| (f.name(), f)).collect();
                m.members
                    .iter()
                    .zip(m.pattern.fields.iter())
                    .find_map(|((name, value), column)| {
                        column
                            .cell_type
                            .store_mismatch(value)
                            .map(|reason| format!("the mixin's member `{}`: {}", name, reason))
                    })
                    .or_else(|| {
                        defaults_mismatch(&m.defaults, |name| fields.get(name).copied())
                            .map(|reason| format!("the mixin's {}", reason))
                    })
            }
        })
    }

    pub fn kind(&self) -> StructKind {
        match &self.shape {
            Shape::Data(_) => StructKind::Data,
            Shape::Instance(_) => StructKind::Instance,
            Shape::Class(_) => StructKind::Class,
            Shape::Mixin(_) => StructKind::Mixin,
        }
    }

    pub fn is_class(&self) -> bool {
        matches!(self.shape, Shape::Class(_))
    }

    /// This struct's data, if it is a class.
    pub fn as_class(&self) -> Option<&Arc<ClassData>> {
        match &self.shape {
            Shape::Class(c) => Some(c),
            _ => None,
        }
    }

    /// This struct's data, if it is a mixin.
    pub fn as_mixin(&self) -> Option<&Arc<MixinData>> {
        match &self.shape {
            Shape::Mixin(m) => Some(m),
            _ => None,
        }
    }

    /// The class this struct is an instance of, if any.
    pub fn class(&self) -> Option<Struct> {
        match &self.shape {
            Shape::Instance(i) => Some(Struct {
                shape: Shape::Class(i.class.clone()),
            }),
            _ => None,
        }
    }

    /// Whether this struct and `other` are both instances of the one class, and so have
    /// the one type, its pattern.
    pub fn is_instance_of_same_class(&self, other: &Struct) -> bool {
        match (&self.shape, &other.shape) {
            (Shape::Instance(a), Shape::Instance(b)) => Arc::ptr_eq(&a.class, &b.class),
            _ => false,
        }
    }

    /// The name of a class or mixin: the first variable it was declared to, if any.
    pub fn name(&self) -> Option<&AnyStr> {
        match &self.shape {
            Shape::Class(c) => c.name(),
            Shape::Mixin(m) => m.name(),
            _ => None,
        }
    }

    /// Names a class or mixin `name`, unless it already has a name: the first name a
    /// class or mixin is given is its name for good, whatever it is later bound to.
    /// Does nothing to any other struct. A class is immutable and shared, so this is the
    /// one thing about it that can still change, once, and without a lock.
    pub fn propose_name(&self, name: impl Into<AnyStr>) {
        let slot = match &self.shape {
            Shape::Class(c) => &c.name,
            Shape::Mixin(m) => &m.name,
            _ => return,
        };
        if slot.get().is_none() {
            let _ = slot.set(name.into());
        }
    }

    /// Classes and mixins can't be changed.
    pub fn is_frozen(&self) -> bool {
        matches!(self.shape, Shape::Class(_) | Shape::Mixin(_))
    }

    /// A class's or mixin's default values for its instance fields, by name.
    pub fn field_defaults(&self) -> Vec<(AnyStr, Value)> {
        match &self.shape {
            Shape::Class(c) => c.defaults.clone(),
            Shape::Mixin(m) => m.defaults.clone(),
            _ => Vec::new(),
        }
    }

    pub fn from_vec(values: Vec<Value>, types: Vec<ColumnType>) -> Struct {
        Struct::data(
            values
                .into_iter()
                .zip(types)
                .map(|(value, column)| (column.name_any().clone(), value))
                .collect(),
        )
    }

    /// The type of this struct: one field per member in `keys()` order, typed by the
    /// member's current value. An instance's type is its class's pattern, shared (O(1),
    /// no lock): its class's members, typed when the class was created, then its
    /// declared fields with their declared types, whatever they currently hold. A
    /// class's or mixin's type is its members only; see `pattern_type` for the type it
    /// stands for when used as a type.
    pub fn struct_type(&self) -> Arc<StructType> {
        match &self.shape {
            Shape::Instance(i) => i.class.pattern.clone(),
            _ => self.struct_type_guarded(&mut HashSet::new(), &mut HashMap::new(), 0),
        }
    }

    /// The type a value has to have to be compatible with this struct, as a type pattern
    /// (a parameter annotated `|$p: $point|`, `cast $x $point`): for a class, its
    /// instances' type -- its members, then its declared fields; for a mixin, the type of
    /// an instance of a class including it -- its members, then the fields it
    /// contributes. Both are computed once, when the class or mixin is created, and
    /// handed out shared. For anything else, its own type (`struct_type`).
    pub fn pattern_type(&self) -> Arc<StructType> {
        match &self.shape {
            Shape::Class(c) => c.pattern.clone(),
            Shape::Mixin(m) => m.pattern.clone(),
            _ => self.struct_type(),
        }
    }

    // `path` holds the identities of the structs currently being typed. A struct that is
    // (transitively, through nested struct members) its own member contributes
    // `empty_struct()` rather than recursing forever. `memo` caches the type of every struct
    // already derived during this one derivation, so structs shared between members (a DAG)
    // are typed once; the cached type is an `Arc<StructType>`, so reusing it is O(1), and
    // every struct type derived from it shares it (which equality, compatibility and pup
    // serialization all exploit, by `Arc` address). A node reached through a cycle may be
    // memoized with the back-edge as `empty_struct()` -- the types of cyclic structures are
    // approximate anyway. Lists and dicts carry their element types as declared, so they
    // never need to be walked here.
    fn struct_type_guarded(
        &self,
        path: &mut HashSet<u64>,
        memo: &mut HashMap<u64, Arc<StructType>>,
        depth: usize,
    ) -> Arc<StructType> {
        if let Shape::Instance(i) = &self.shape {
            return i.class.pattern.clone();
        }
        if let Some(t) = memo.get(&self.id()) {
            return t.clone();
        }
        path.insert(self.id());
        let typed = |(name, value): (AnyStr, Value)| {
            let cell_type = match &value {
                // An instance's type is its class's pattern: O(1), whatever the depth.
                Value::Struct(inner) if inner.kind() == StructKind::Instance => {
                    ValueType::Struct(inner.struct_type())
                }
                Value::Struct(inner) if path.contains(&inner.id()) => ValueType::empty_struct(),
                // Past this depth the type is approximated, like a cycle, so that
                // deriving the type of an arbitrarily deep struct can't overflow the stack.
                Value::Struct(_) if depth >= MAX_TYPE_DEPTH => ValueType::empty_struct(),
                Value::Struct(inner) => {
                    ValueType::Struct(inner.struct_type_guarded(path, memo, depth + 1))
                }
                other => other.value_type(),
            };
            field_column(name, cell_type)
        };
        let columns: Vec<ColumnType> = self.local_elements().into_iter().map(typed).collect();
        path.remove(&self.id());
        let t = Arc::new(StructType::new(columns));
        memo.insert(self.id(), t.clone());
        t
    }

    /// The type an instance's class declares for its field `name`, if it declares one:
    /// one hash lookup in the class.
    pub fn declared_field_type(&self, name: &str) -> Option<ValueType> {
        match &self.shape {
            Shape::Instance(i) => i.class.field(name).map(|(_, f)| f.cell_type.clone()),
            _ => None,
        }
    }

    pub fn local_signature(&self) -> Vec<ColumnType> {
        self.local_elements()
            .into_iter()
            .map(|(name, value)| field_column(name, value.value_type()))
            .collect()
    }

    /// This struct's own members, in order: a data struct's members, an instance's
    /// fields (not its class's members), a class's or mixin's members.
    pub fn local_elements(&self) -> Vec<(AnyStr, Value)> {
        match &self.shape {
            Shape::Data(d) => {
                let data = d.lock();
                data.lookup
                    .iter()
                    .map(|(name, idx)| (name.clone(), data.cells[*idx].clone()))
                    .collect()
            }
            Shape::Instance(i) => {
                let values = i.values.lock().clone();
                i.class
                    .instance_fields
                    .iter()
                    .map(|f| f.name_any().clone())
                    .zip(values)
                    .collect()
            }
            Shape::Class(c) => c.members.entries.clone(),
            Shape::Mixin(m) => m.members.entries.clone(),
        }
    }

    pub fn to_row(&self) -> Row {
        Row::new(match &self.shape {
            Shape::Data(d) => d.lock().cells.clone(),
            Shape::Instance(i) => i.values.lock().clone(),
            Shape::Class(c) => c.members.iter().map(|(_, v)| v.clone()).collect(),
            Shape::Mixin(m) => m.members.iter().map(|(_, v)| v.clone()).collect(),
        })
    }

    /// The member `name`. For an instance, one lock-free hash lookup in its class for a
    /// field (then its value, under the instance's one lock), else one in its class's
    /// members.
    pub fn get(&self, name: &str) -> Option<Value> {
        match &self.shape {
            Shape::Data(d) => {
                let data = d.lock();
                data.lookup.get(name).map(|idx| data.cells[*idx].clone())
            }
            Shape::Instance(i) => match i.class.field_index.get(name) {
                Some(idx) => Some(i.values.lock()[*idx].clone()),
                None => i.class.members.get(name).cloned(),
            },
            Shape::Class(c) => c.members.get(name).cloned(),
            Shape::Mixin(m) => m.members.get(name).cloned(),
        }
    }

    /// The struct's member names: for an instance, its class's members, then its
    /// fields; otherwise its own members, in order.
    pub fn keys(&self) -> Vec<AnyStr> {
        match &self.shape {
            Shape::Data(d) => d.lock().lookup.keys().cloned().collect(),
            Shape::Instance(i) => i
                .class
                .members
                .names()
                .cloned()
                .chain(i.class.instance_fields.iter().map(|f| f.name_any().clone()))
                .collect(),
            Shape::Class(c) => c.members.names().cloned().collect(),
            Shape::Mixin(m) => m.members.names().cloned().collect(),
        }
    }

    /// The struct's members by name, in `keys()` order.
    pub fn map(&self) -> OrderedMap<AnyStr, Value> {
        let mut map = OrderedMap::new();
        if let Shape::Instance(i) = &self.shape {
            for (name, value) in i.class.members.iter() {
                map.insert(name.clone(), value.clone());
            }
        }
        for (name, value) in self.local_elements() {
            map.insert(name, value);
        }
        map
    }

    /// Sets the member `name`, returning its previous value, if any. A data struct gains
    /// the member if it doesn't have it; an instance can only have a declared field set
    /// (its type isn't checked here: a caller that sets a field checks it first, as
    /// `__setitem__` does, or checks the whole instance later, as the deserializer
    /// does, see `type_mismatch`); a class or mixin can't be changed at all.
    pub fn set(&self, name: &str, value: Value) -> CrushResult<Option<Value>> {
        match &self.shape {
            Shape::Data(d) => {
                let mut data = d.lock();
                match data.lookup.get(name).cloned() {
                    None => {
                        let idx = data.cells.len();
                        data.lookup.insert(AnyStr::Owned(ArcStr::from(name)), idx);
                        data.cells.push(value);
                        Ok(None)
                    }
                    Some(idx) => Ok(Some(data.cells.replace(idx, value))),
                }
            }
            Shape::Instance(i) => match i.class.field_index.get(name) {
                Some(idx) => Ok(Some(i.values.lock().replace(*idx, value))),
                None => data_error(format!("`{}` isn't a field of this instance's class", name)),
            },
            Shape::Class(_) | Shape::Mixin(_) => {
                data_error(format!("Can't set `{}`: classes and mixins are frozen", name))
            }
        }
    }

    /// A copy of this struct whose values are materialized, as part of the
    /// materialization `m` (see `materialize.rs`). A data struct's type is its values'
    /// types, so a materialized one's stream field is a table field. A class or a mixin
    /// is never materialized (user decision). An instance is copied as an instance of
    /// the same class, holding its materialized field values, only if each field's
    /// declared type still accepts its value (`ValueTypeExt::stores`): an instance's
    /// fields can't change type.
    pub(crate) fn materialize_in(&self, m: &mut Materializer) -> MaterializeResult<Struct> {
        let original = Value::Struct(self.clone());
        let copy = match &self.shape {
            Shape::Class(_) => {
                return Err(MaterializeError::refused(
                    format!("the class `{}`", self),
                    "classes and mixins are never materialized".to_string(),
                ));
            }
            Shape::Mixin(_) => {
                return Err(MaterializeError::refused(
                    format!("the mixin `{}`", self),
                    "classes and mixins are never materialized".to_string(),
                ));
            }
            Shape::Data(d) => m.shared(self.id(), &original, "a struct", |m| {
                let (lookup, cells) = {
                    let data = d.lock();
                    (data.lookup.clone(), data.cells.clone())
                };
                let mut names = vec![None; cells.len()];
                for (name, idx) in lookup.iter() {
                    names[*idx] = Some(name.clone());
                }
                let cells = cells
                    .into_iter()
                    .zip(names)
                    .map(|(v, name)| {
                        v.materialize_in(m).map_err(|e| {
                            e.at(|| format!(".{}", name.map(|n| n.to_string()).unwrap_or_default()))
                        })
                    })
                    .collect::<MaterializeResult<Vec<_>>>()?;
                Ok(Value::Struct(Struct {
                    shape: Shape::Data(Arc::new(Mutex::new(DataStruct { lookup, cells }))),
                }))
            })?,
            Shape::Instance(i) => m.shared(self.id(), &original, "an instance", |m| {
                let fields = &i.class.instance_fields;
                let values = i.values.lock().clone();
                let values = values
                    .into_iter()
                    .zip(fields.iter())
                    .map(|(v, field)| v.materialize_in(m).map_err(|e| e.at(|| format!(".{}", field.name()))))
                    .collect::<MaterializeResult<Vec<_>>>()?;
                let changed = with_is_memo(|| {
                    fields
                        .iter()
                        .zip(values.iter())
                        .filter(|(field, value)| !field.cell_type.stores(value))
                        .map(|(field, value)| {
                            format!(
                                "`{}` (declared `{}`, would become `{}`)",
                                field.name(),
                                field.cell_type.brief(),
                                value.value_type().brief()
                            )
                        })
                        .collect::<Vec<_>>()
                });
                if !changed.is_empty() {
                    return Err(MaterializeError::refused(
                        format!("an instance of `{}`", Struct { shape: Shape::Class(i.class.clone()) }),
                        format!("an instance's fields can't change type, and these would: {}", changed.join(", ")),
                    ));
                }
                Ok(Value::Struct(Struct::instance_with_values(i.class.clone(), values)))
            })?,
        };
        match copy {
            Value::Struct(s) => Ok(s),
            _ => unreachable!("a struct's copy is a struct"),
        }
    }
}

/// A struct as the command that builds it: `$struct.of a=1 b="x"` for a data struct,
/// `$point.new x=1.0 y=2.0` for an instance (its class's display, then `.new` and its own
/// fields, in declaration order). A class or mixin displays as a reference to it, `$point`,
/// by the name of the first variable it was declared to (see `propose_name`), or as
/// `<anonymous class>`/`<anonymous mixin>` if it has none. Each field value is written as
/// `fmt_element` does, as an argument.
impl DisplayNonRecursive for Struct {
    fn fmt_non_recursive(
        &self,
        f: &mut Formatter<'_>,
        seen: &mut HashSet<u64>,
    ) -> std::fmt::Result {
        match &self.shape {
            Shape::Class(c) => return fmt_frozen_name(f, c.name(), "class"),
            Shape::Mixin(m) => return fmt_frozen_name(f, m.name(), "mixin"),
            Shape::Data(_) | Shape::Instance(_) => {}
        }
        if seen.contains(&self.id()) {
            return f.write_str("...");
        }
        seen.insert(self.id());

        match &self.shape {
            Shape::Instance(i) => {
                fmt_frozen_name(f, i.class.name(), "class")?;
                f.write_str(".new")?;
            }
            _ => f.write_str("$struct.of")?,
        }

        for (name, value) in self.local_elements().iter() {
            f.write_str(" ")?;
            name.fmt(f)?;
            f.write_str("=")?;
            fmt_element(value, f, seen, ElementContext::Argument)?;
        }
        Ok(())
    }
}

/// `$name`, or `<anonymous {what}>`.
fn fmt_frozen_name(f: &mut Formatter<'_>, name: Option<&AnyStr>, what: &str) -> std::fmt::Result {
    match name {
        Some(name) => write!(f, "${}", name),
        None => write!(f, "<anonymous {}>", what),
    }
}

/// Where `fmt_element` writes a value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ElementContext {
    /// A struct field's value, written as a command-mode argument.
    Argument,
    /// A list's element, or a dict's key or value, inside an expression-mode literal
    /// (`[1, 2]`, `{a: 1}`).
    Literal,
}

/// A value inside a struct's, list's or dict's display, written so that it reads as the
/// code it would be there: a value with a literal as that literal (`1`, `1.0`, `abc`,
/// `"x y"`, `5s`, `$integer`, see `Repr`), bare, a negative number or duration without
/// the parentheses its repr has (`-5`; in expression mode that is a number, and a
/// struct's display shows it so too, a user decision); a data struct or an instance, a
/// command invocation, in a `$()`; a class or mixin (`$point`) and a command or closure,
/// bare. A list or a dict displays as an expression-mode literal, so as a struct field
/// (a command-mode argument) it is in `()`, and inside a list or dict, already an
/// expression, bare: `[[1, 2], {a: 1}]` is itself a valid literal. Anything else (the
/// empty value, a time, binary data, a table or stream, a scope) has no literal, and is
/// written as it displays anywhere else. A struct, list or dict already being displayed
/// is `...`, as everywhere.
pub fn fmt_element(
    value: &Value,
    f: &mut Formatter<'_>,
    seen: &mut HashSet<u64>,
    context: ElementContext,
) -> std::fmt::Result {
    let wrap = |f: &mut Formatter<'_>, seen: &mut HashSet<u64>, open: &str, id: u64| {
        if seen.contains(&id) {
            return f.write_str("...");
        }
        f.write_str(open)?;
        value.fmt_non_recursive(f, seen)?;
        f.write_str(")")
    };
    match value {
        Value::Struct(s) => match s.kind() {
            StructKind::Data | StructKind::Instance => wrap(f, seen, "$(", s.id()),
            StructKind::Class | StructKind::Mixin => s.fmt_non_recursive(f, seen),
        },
        Value::List(_) | Value::Dict(_) if context == ElementContext::Literal => {
            value.fmt_non_recursive(f, seen)
        }
        Value::List(l) => wrap(f, seen, "(", l.id()),
        Value::Dict(d) => wrap(f, seen, "(", d.id()),
        Value::Command(_) => value.fmt_non_recursive(f, seen),
        Value::String(s) if context == ElementContext::Literal => {
            f.write_str(&crate::lang::value::repr_string_in_expression(s))
        }
        Value::Integer(_) | Value::Float(_) | Value::Duration(_) => match value.repr() {
            Ok(text) => f.write_str(without_negative_parens(&text)),
            Err(_) => value.fmt_non_recursive(f, seen),
        },
        _ => match value.repr() {
            Ok(text) => f.write_str(&text),
            Err(_) => value.fmt_non_recursive(f, seen),
        },
    }
}

/// A negative number's or duration's repr without the parentheses repr puts around it
/// (`(-5)` is `-5`): a struct's display shows `n=-5` (user decision), though a bare `-5`
/// isn't a number in command mode. `(-$float.infinity)` is an expression, not a negative
/// literal, and keeps them.
fn without_negative_parens(text: &str) -> &str {
    match text.strip_prefix("(-").and_then(|t| t.strip_suffix(')')) {
        Some(inner) if !inner.contains('$') => &text[1..text.len() - 1],
        _ => text,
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
        )
        .unwrap()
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
        assert_eq!(instance.kind(), StructKind::Instance);
        assert!(!instance.is_frozen());
        assert!(class.is_frozen());
        assert!(class.class().is_none());
    }

    /// A class keeps the first name it is given. A class is never materialized, at the
    /// top or nested in a value being materialized.
    #[test]
    fn a_class_keeps_its_first_name() {
        let class = class_with_len();
        assert!(class.name().is_none());
        class.propose_name("point");
        class.propose_name("alias");
        assert_eq!(class.name().map(|n| n.to_string()), Some("point".to_string()));
        assert!(Value::Struct(class.clone()).materialize().is_err());
        let nested = Value::List(Arc::new(crate::lang::data::list::List::new(
            ValueType::Any,
            vec![Value::Struct(class.clone())],
        )));
        assert!(nested.materialize().is_err());
        // Naming a data struct does nothing.
        let data = Struct::empty();
        data.propose_name("s");
        assert!(data.name().is_none());
    }

    #[test]
    fn display_is_the_command_that_builds_the_struct() {
        let class = class_with_len();
        let instance = Struct::new_instance(vec![("x".into(), Value::Integer(1))], class.clone()).unwrap();
        assert_eq!(class.to_string(), "<anonymous class>");
        assert_eq!(instance.to_string(), "<anonymous class>.new x=1");
        class.propose_name("point");
        assert_eq!(class.to_string(), "$point");
        assert_eq!(instance.to_string(), "$point.new x=1");
        let data = Struct::new(
            vec![
                ("a", Value::Integer(-2)),
                ("b", Value::from("x y")),
                ("f", Value::Float(1.0)),
                ("i", Value::Struct(instance)),
                ("c", Value::Struct(class)),
                ("e", Value::Empty),
            ],
            None,
        );
        assert_eq!(
            data.to_string(),
            "$struct.of a=-2 b=\"x y\" f=1.0 i=$($point.new x=1) c=$point e=<empty>"
        );
    }

    #[test]
    fn a_negative_number_field_displays_without_parentheses() {
        let data = Struct::new(
            vec![
                ("n", Value::Integer(-5)),
                ("f", Value::Float(-1.5)),
                ("d", Value::Duration(chrono::Duration::seconds(-5))),
                ("i", Value::Float(f64::NEG_INFINITY)),
            ],
            None,
        );
        assert_eq!(data.to_string(), "$struct.of n=-5 f=-1.5 d=-5s i=(-$float.infinity)");
        // `repr` itself keeps them: it must paste back in command mode.
        assert_eq!(Value::Integer(-5).repr().unwrap(), "(-5)");
    }

    /// A field's position comes from the class's one name -> index map, shared by every
    /// instance; the instance holds only its values, in declaration order.
    #[test]
    fn instance_fields_are_found_by_index_through_the_class_map() {
        let fields: Vec<ColumnType> = (0..5)
            .map(|i| ColumnType::new_from_string(format!("f{}", i), ValueType::Integer, String::new()))
            .collect();
        let class = Struct::new_class(
            vec![("m", Value::Integer(-1))],
            fields.clone(),
        )
        .unwrap();
        let data = class.as_class().unwrap();
        for (i, f) in fields.iter().enumerate() {
            let (idx, column) = data.field(f.name()).unwrap();
            assert_eq!(idx, i);
            assert_eq!(column.name(), f.name());
        }
        assert!(data.field("m").is_none());
        // Given in reverse order, stored in declaration order.
        let instance = Struct::new_instance(
            fields
                .iter()
                .enumerate()
                .rev()
                .map(|(i, f)| (f.name_any().clone(), Value::Integer(i as i128)))
                .collect(),
            class.clone(),
        )
        .unwrap();
        let local: Vec<(String, Value)> = instance
            .local_elements()
            .into_iter()
            .map(|(n, v)| (n.to_string(), v))
            .collect();
        for (i, (name, value)) in local.iter().enumerate() {
            assert_eq!(name, &format!("f{}", i));
            assert!(*value == Value::Integer(i as i128));
        }
        assert!(instance.set("f3", Value::Integer(30)).unwrap() == Some(Value::Integer(3)));
        assert!(instance.get("f3") == Some(Value::Integer(30)));
        assert!(instance.declared_field_type("f3") == Some(ValueType::Integer));
        assert!(instance.declared_field_type("m").is_none());
        // An instance can't gain members, and a class can't be changed at all.
        assert!(instance.set("nope", Value::Integer(1)).is_err());
        assert!(instance.set("m", Value::Integer(1)).is_err());
        assert!(class.set("m", Value::Integer(1)).is_err());
        assert!(class.get("m") == Some(Value::Integer(-1)));
    }

    /// Every constructor holds a struct to the types it declares: an instance's fields
    /// to its class's, a class's members to its pattern, and defaults to their fields.
    #[test]
    fn constructors_check_declared_types() {
        let field = || vec![ColumnType::new("x", ValueType::Integer, "x.")];
        let class = Struct::new_class(Vec::<(&str, Value)>::new(), field()).unwrap();
        assert!(Struct::new_instance(vec![("x".into(), Value::Integer(1))], class.clone()).is_ok());
        let Err(err) = Struct::new_instance(vec![("x".into(), Value::from("one"))], class) else {
            panic!("a field of the wrong type was accepted");
        };
        assert!(err.message().contains("`x`"), "{}", err.message());

        let members = || vec![("m", Value::Integer(1))];
        let pattern = |member_type: ValueType| {
            Arc::new(StructType::new(vec![ColumnType::new("m", member_type, "m."), field()[0].clone()]))
        };
        assert!(Struct::new_class_with_defaults(members(), field(), vec![], pattern(ValueType::Integer)).is_ok());
        let Err(err) = Struct::new_class_with_defaults(members(), field(), vec![], pattern(ValueType::String)) else {
            panic!("a member of the wrong type was accepted");
        };
        assert!(err.message().contains("`m`"), "{}", err.message());

        let default = |v: Value| vec![(AnyStr::from("x"), v)];
        assert!(
            Struct::new_class_with_defaults(members(), field(), default(Value::Integer(2)), pattern(ValueType::Integer))
                .is_ok()
        );
        for defaults in [default(Value::from("two")), vec![(AnyStr::from("y"), Value::Integer(2))]] {
            assert!(
                Struct::new_class_with_defaults(members(), field(), defaults.clone(), pattern(ValueType::Integer))
                    .is_err()
            );
            assert!(Struct::new_mixin_with_defaults(members(), field(), defaults, vec![], vec![]).is_err());
        }
        assert!(Struct::new_mixin_with_defaults(members(), field(), default(Value::Integer(2)), vec![], vec![]).is_ok());
    }

    #[test]
    fn new_instance_requires_a_class_and_exactly_its_fields() {
        let data = Struct::new(vec![("len", Value::Integer(3))], None);
        assert!(Struct::new_instance(vec![], data).is_err());
        let mixin = Struct::new_mixin(vec![("len", Value::Integer(3))], vec![], vec![]).unwrap();
        assert!(mixin.is_frozen());
        assert!(Struct::new_instance(vec![], mixin).is_err());
        let class = class_with_len();
        assert!(Struct::new_instance(vec![], class.clone()).is_err());
        assert!(
            Struct::new_instance(
                vec![("x".into(), Value::Integer(1)), ("x".into(), Value::Integer(2))],
                class.clone()
            )
            .is_err()
        );
        assert!(
            Struct::new_instance(
                vec![("x".into(), Value::Integer(1)), ("len".into(), Value::Integer(2))],
                class
            )
            .is_err()
        );
    }

    #[test]
    fn a_member_and_a_field_cant_share_a_name() {
        let both = |what| {
            vec![ColumnType::new(what, ValueType::Integer, "x"), ColumnType::new("y", ValueType::Integer, "y")]
        };
        assert!(Struct::new_class(vec![("x", Value::Integer(1))], both("x")).is_err());
        assert!(Struct::new_class(vec![("x", Value::Integer(1))], both("y")).is_err());
        assert!(Struct::new_class(vec![("x", Value::Integer(1))], both("z")).is_ok());
        assert!(Struct::new_mixin(vec![("x", Value::Integer(1))], both("x"), vec![]).is_err());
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
        )
        .unwrap();
        let inner = Struct::new(vec![("a", Value::Integer(1))], None);
        let instance =
            Struct::new_instance(vec![("next".into(), Value::Struct(inner))], class).unwrap();
        let t = instance.struct_type();
        let fields: Vec<(String, ValueType)> = t
            .fields
            .iter()
            .map(|c| (c.name().to_string(), c.cell_type.clone()))
            .collect();
        // `next` has its declared type, not its value's; the class member `len` is typed
        // by its value.
        assert_eq!(
            fields,
            vec![
                ("len".to_string(), ValueType::Integer),
                ("next".to_string(), ValueType::Any),
            ]
        );
    }

    /// An instance's type is its class's stored pattern, the same `Arc`: deriving it
    /// rebuilds nothing, and neither does the type of a data struct holding an instance.
    #[test]
    fn instance_type_is_its_class_pattern() {
        let class = class_with_len();
        let instance =
            Struct::new_instance(vec![("x".into(), Value::Integer(1))], class.clone()).unwrap();
        let pattern = class.as_class().unwrap().pattern().clone();
        assert!(Arc::ptr_eq(&instance.struct_type(), &pattern));
        assert!(Arc::ptr_eq(&instance.pattern_type(), &pattern));
        let ValueType::Struct(t) = Value::Struct(instance.clone()).value_type() else {
            panic!("not a struct type")
        };
        assert!(Arc::ptr_eq(&t, &pattern));
        let holder = Struct::new(vec![("i", Value::Struct(instance))], None);
        let ValueType::Struct(nested) = &holder.struct_type().fields[0].cell_type else {
            panic!("not a struct type")
        };
        assert!(Arc::ptr_eq(nested, &pattern));
    }

    #[test]
    fn a_class_pattern_must_be_its_members_then_its_fields() {
        let fields = vec![ColumnType::new("x", ValueType::Integer, "x")];
        let member = |name| ColumnType::new(name, ValueType::Integer, "m");
        let make = |pattern: Vec<ColumnType>| {
            Struct::new_class_with_defaults(
                vec![("len", Value::Integer(3))],
                fields.clone(),
                Vec::new(),
                Arc::new(StructType::new(pattern)),
            )
        };
        assert!(make(vec![member("len"), fields[0].clone()]).is_ok());
        // A member must be of the type the pattern gives it.
        assert!(make(vec![ColumnType::new("len", ValueType::Command, "m"), fields[0].clone()]).is_err());
        assert!(make(vec![]).is_err());
        assert!(make(vec![member("other"), fields[0].clone()]).is_err());
        assert!(make(vec![member("len"), ColumnType::new("x", ValueType::Float, "x")]).is_err());
        assert!(make(vec![fields[0].clone(), member("len")]).is_err());
    }

    #[test]
    fn mixin_type_is_its_members_and_its_pattern_adds_its_fields() {
        let mixin = Struct::new_mixin(
            vec![("len", Value::Integer(3))],
            vec![ColumnType::new("z", ValueType::Float, "the z coordinate.")],
            vec![ColumnType::new("cmp", ValueType::Command, "comparison.")],
        )
        .unwrap();
        let t = mixin.struct_type();
        assert_eq!(t.fields.len(), 1);
        assert_eq!(t.fields[0].name(), "len");
        assert_eq!(t.fields[0].cell_type, ValueType::Integer);
        let p = mixin.pattern_type();
        assert_eq!(p.fields.len(), 2);
        assert_eq!(p.fields[1].name(), "z");
        assert!(Arc::ptr_eq(&p, &mixin.pattern_type()));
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
        s.set("me", l.into()).unwrap();
        s.set("direct", Value::Struct(s.clone())).unwrap();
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
