use crate::lang::any_str::AnyStr;
/// All the different types a value can have.
///
/// The type itself, along with its self-contained methods and `Display` impl, now lives in
/// the standalone `types` crate (see that crate's docs for why) and is re-exported here under
/// its traditional path. Everything below is the part that couldn't move with it: methods
/// that need `crush`-only machinery (`Command`, `Value`, `CrushResult`, the builtin type
/// registry) live on the `ValueTypeExt` extension trait instead of as inherent methods,
/// since only the crate that defines a type may add inherent impls for it.
use crate::lang::command::Command;
use crate::lang::data::table::ColumnTypeExt;
use crate::lang::errors::{CrushResult, command_error, error};
use crate::lang::help::Help;
use crate::lang::{data::table::{ColumnFormat, ColumnType}, value::Value};
use crate::util::glob::Glob;
use const_format::formatcp;
use itertools::Itertools;
use ordered_map::OrderedMap;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
pub use ::types::ValueType;

/// A type, as the `is` memo identifies it: structurally and exactly, so that equal types
/// share their memo entries whatever their addresses (a type read from pup is a separate
/// copy per field that declares it, so K classes declaring `list $integer` hold K
/// different but equal types, which would otherwise each walk a list they all share),
/// and unequal types never do. Built bottom-up from the ids of a type's parts, so that
/// every type node is identified once, in time proportional to its own size, never its
/// whole subtree's: two keys are compared and hashed by their own ids and names only,
/// never by descending into the types they stand for.
#[derive(PartialEq, Eq, Hash)]
enum TypeKey {
    List(usize),
    Dict(usize, usize),
    OneOf(Vec<usize>),
    /// A struct type's fields (name, format, type id), sorted, since a struct type's
    /// equality ignores the order of its fields.
    Struct(Vec<(AnyStr, ColumnFormat, usize)>),
    /// A table type's columns, in order: which kind of table, and each column's name,
    /// format and type id.
    Table(u8, Vec<(AnyStr, ColumnFormat, usize)>),
    /// Any other type, which has no parts: by its own `Eq`/`Hash`.
    Leaf(ValueType),
}

/// What keeps a type node the memo identified by address alive for as long as the memo
/// records that address, so it can't be freed and the address reused by another type.
/// Never read, only held.
#[allow(dead_code)]
enum Pin {
    /// A struct type, by the address of its shared `StructType`.
    Struct(Arc<::types::StructType>),
    /// A table type's columns, by the address of its shared column list.
    Columns(Arc<[ColumnType]>),
}

/// A memoized check: a value (a struct by identity, a list or dict by the address of its
/// shared `Arc`) against a type (by its `TypeKey` id), in one mode (`stored` or not).
type IsKey = (usize, bool, u64);

struct IsMemo {
    // The list, dict and `one_of` roots checked against so far, as the memo's own
    // copies, one per distinct type, by type id (see `with_root`). Each copy's nodes,
    // and everything reachable from them, live as long as it does.
    roots: std::collections::HashMap<usize, Arc<ValueType>>,
    // The id of each type node identified so far, by its address (and, for a struct or
    // table, a tag: a table's shared column list may be shared by tables of different
    // kinds). Each address lies within a root in `roots`, or is the shared part pinned
    // alongside it here, so no address is reused by another type while it is recorded.
    type_ids: std::collections::HashMap<(usize, u8), (usize, Option<Pin>)>,
    // The id of each distinct type identified so far.
    types: std::collections::HashMap<TypeKey, usize>,
    // Results of the checks done so far during the outermost `with_is_memo` in progress.
    // Each entry keeps its value alive, so no key can be reused by another value while
    // the memo lasts.
    results: std::collections::HashMap<IsKey, (bool, Value)>,
}

thread_local! {
    /// How many `with_is_memo` calls are in progress on this thread. Kept apart from
    /// the memo itself, so leaving one always lowers it, even when the memo can't be
    /// borrowed then.
    static IS_MEMO_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static IS_MEMO: std::cell::RefCell<IsMemo> = std::cell::RefCell::new(IsMemo {
        roots: std::collections::HashMap::new(),
        type_ids: std::collections::HashMap::new(),
        types: std::collections::HashMap::new(),
        results: std::collections::HashMap::new(),
    });
}

/// Empties the memo, returning what it held, to be dropped by the caller outside the
/// borrow, in case dropping something takes the memo again. Nothing if the memo is
/// borrowed.
fn take_memo_entries() -> Option<(
    std::collections::HashMap<IsKey, (bool, Value)>,
    std::collections::HashMap<(usize, u8), (usize, Option<Pin>)>,
    std::collections::HashMap<usize, Arc<ValueType>>,
)> {
    IS_MEMO.with(|m| {
        let mut m = m.try_borrow_mut().ok()?;
        m.types.clear();
        Some((
            std::mem::take(&mut m.results),
            std::mem::take(&mut m.type_ids),
            std::mem::take(&mut m.roots),
        ))
    })
}

/// Runs `f` with the `is` memo active, clearing it once the outermost call is done.
/// Every `is`/`mismatch` call inside `f` shares the one memo, so a caller checking many
/// values that share parts (pup's validation pass, say) checks each shared struct, list
/// or dict against a given type -- or any type equal to it -- once.
pub(crate) fn with_is_memo<T>(f: impl FnOnce() -> T) -> T {
    /// Leaves the memo on drop, so a panic in `f` can't leave the depth raised and the
    /// memo's entries (and the values they hold) behind for the next check on this thread.
    struct Leave;
    impl Drop for Leave {
        fn drop(&mut self) {
            let depth = IS_MEMO_DEPTH.with(|d| {
                d.set(d.get() - 1);
                d.get()
            });
            if depth == 0 {
                // `try_borrow_mut`: if a panic unwound out of a borrow, it was released
                // on the way, but never panic in a drop that may run during unwinding.
                // If it can't be borrowed, the entries are left behind for the next
                // outermost call to clear when it starts.
                drop(take_memo_entries());
            }
        }
    }
    if IS_MEMO_DEPTH.with(|d| d.replace(d.get() + 1)) == 0 {
        // Anything a previous outermost call couldn't clear when it left.
        drop(take_memo_entries());
    }
    let _leave = Leave;
    f()
}

/// Runs `check` inside the memo against `this`. `type_id` identifies a list, dict or
/// `one_of` node by its address, so such a root is checked as the memo's own copy, which
/// lives as long as the memo (see `IsMemo::roots`); a copy is made once per distinct type
/// (equal types share one), however many checks against it run inside one outer memo.
/// Any other root needs no copy: a struct type or table is identified by the address of
/// its shared part, which `type_id` pins itself, and every other type has no parts and
/// isn't identified by address at all.
fn with_root<T>(this: &ValueType, check: impl FnOnce(&ValueType) -> T) -> T {
    with_is_memo(|| match this {
        ValueType::List(Some(_)) | ValueType::Dict(Some(_)) | ValueType::OneOf(_) => {
            let id = structural_id(this);
            let root = IS_MEMO.with(|m| m.borrow().roots.get(&id).cloned());
            let root = match root {
                Some(root) => root,
                None => {
                    let root = Arc::new(this.clone());
                    IS_MEMO.with(|m| m.borrow_mut().roots.insert(id, root.clone()));
                    root
                }
            };
            check(&root)
        }
        _ => check(this),
    })
}

/// The memo's id of `this`, as `type_id` gives it, but without identifying (or
/// recording) its list, dict and `one_of` nodes by address, so it works on a type the
/// memo doesn't hold: for `with_root` to find the root already pinned for an equal type.
/// Linear in those nodes; a struct type or table part goes through `type_id`, by the
/// address of its shared part.
fn structural_id(this: &ValueType) -> usize {
    let key = match this {
        ValueType::Struct(_)
        | ValueType::Table(_)
        | ValueType::TableInputStream(_)
        | ValueType::TableOutputStream(_) => return type_id(this),
        ValueType::List(Some(e)) => TypeKey::List(structural_id(e)),
        ValueType::Dict(Some((k, v))) => TypeKey::Dict(structural_id(k), structural_id(v)),
        ValueType::OneOf(types) => TypeKey::OneOf(types.iter().map(structural_id).collect()),
        leaf => TypeKey::Leaf(leaf.clone()),
    };
    IS_MEMO.with(|m| {
        let mut m = m.borrow_mut();
        let next = m.types.len();
        *m.types.entry(key).or_insert(next)
    })
}

fn table_tag(this: &ValueType) -> u8 {
    match this {
        ValueType::Table(_) => 1,
        ValueType::TableInputStream(_) => 2,
        _ => 3,
    }
}

fn column_ids(columns: &[ColumnType]) -> Vec<(AnyStr, ColumnFormat, usize)> {
    columns
        .iter()
        .map(|c| (c.name_any().clone(), c.format, type_id(&c.cell_type)))
        .collect()
}

/// The memo's id of `this` (see `TypeKey`): equal types have equal ids, unequal types
/// unequal ones. Each type node is identified once: a struct type or table by the
/// address of its shared part, which every copy of the type shares; a list, dict or
/// `one_of` by its own address. Recursive only into a node's parts, so no deeper than
/// the type itself; and only on a node not identified before, so in all linear in the
/// number of distinct type nodes. Only for a node of a root pinned by `with_root`.
fn type_id(this: &ValueType) -> usize {
    let (address, pin) = match this {
        ValueType::Struct(s) => ((Arc::as_ptr(s) as usize, 0), Some(Pin::Struct(s.clone()))),
        ValueType::Table(c) | ValueType::TableInputStream(c) | ValueType::TableOutputStream(c) => (
            (Arc::as_ptr(c) as *const ColumnType as usize, table_tag(this)),
            Some(Pin::Columns(c.clone())),
        ),
        _ => ((this as *const ValueType as usize, 0), None),
    };
    if let Some(id) = IS_MEMO.with(|m| m.borrow().type_ids.get(&address).map(|(id, _)| *id)) {
        return id;
    }
    let key = match this {
        ValueType::List(Some(e)) => TypeKey::List(type_id(e)),
        ValueType::Dict(Some((k, v))) => TypeKey::Dict(type_id(k), type_id(v)),
        ValueType::OneOf(types) => TypeKey::OneOf(types.iter().map(type_id).collect()),
        ValueType::Struct(s) => {
            let mut fields = column_ids(&s.fields);
            fields.sort();
            TypeKey::Struct(fields)
        }
        ValueType::Table(c) | ValueType::TableInputStream(c) | ValueType::TableOutputStream(c) => {
            TypeKey::Table(table_tag(this), column_ids(c))
        }
        leaf => TypeKey::Leaf(leaf.clone()),
    };
    IS_MEMO.with(|m| {
        let mut m = m.borrow_mut();
        let next = m.types.len();
        let id = *m.types.entry(key).or_insert(next);
        m.type_ids.insert(address, (id, pin));
        id
    })
}

#[cfg(test)]
fn memo_len() -> usize {
    IS_MEMO.with(|m| m.borrow().results.len())
}

/// How many roots and type nodes the memo holds, and its depth.
#[cfg(test)]
fn memo_sizes() -> (usize, usize, usize) {
    IS_MEMO.with(|m| {
        let m = m.borrow();
        (m.roots.len(), m.type_ids.len(), IS_MEMO_DEPTH.with(|d| d.get()))
    })
}

/// `check()`, memoized under `key`: the members of structs (and the elements of lists
/// and dicts) that share members form a DAG with exponentially many paths, which a plain
/// recursive check would walk one by one. Never recursive itself: the recursion in
/// `check` goes one level deeper into the type each time, so it is bounded by the type's
/// depth, whatever the value's shape.
fn memoized(key: IsKey, value: &Value, check: impl FnOnce() -> bool) -> bool {
    if let Some(res) = IS_MEMO.with(|m| m.borrow().results.get(&key).map(|(res, _)| *res)) {
        return res;
    }
    let res = check();
    IS_MEMO.with(|m| m.borrow_mut().results.insert(key, (res, value.clone())));
    res
}

/// Whether struct `s` has every field the struct type `this` (whose fields are
/// `expected`) requires, with an accepted type.
fn struct_is(
    this: &ValueType,
    expected: &Arc<::types::StructType>,
    s: &crate::lang::data::r#struct::Struct,
    value: &Value,
    stored: bool,
) -> bool {
    use crate::util::identity_arc::Identity;
    memoized((type_id(this), stored, s.id()), value, || {
        expected.fields.iter().all(|field| {
            s.get(field.name())
                .is_some_and(|member| is_memoized(&field.cell_type, &member, stored))
        })
    })
}

/// `ValueTypeExt::is` (or, if `stored`, `ValueTypeExt::stores`), inside an active memo
/// (see `with_is_memo`).
fn is_memoized(this: &ValueType, value: &Value, stored: bool) -> bool {
    match (this, value) {
        // First, so that an `Any` check never pays to derive the value's type.
        (ValueType::Any, _) => true,
        (ValueType::OneOf(types), _) => types.iter().any(|t| is_memoized(t, value, stored)),
        (ValueType::Struct(expected), Value::Struct(s)) => struct_is(this, expected, s, value, stored),
        // Only a struct type accepts a struct (`Any`/`OneOf` were handled above); decide
        // without deriving the struct's type.
        (_, Value::Struct(_)) => false,
        // The unparametrized `list`/`dict` accepts every list/dict.
        (ValueType::List(None), Value::List(_)) | (ValueType::Dict(None), Value::Dict(_)) => true,
        (ValueType::List(Some(expected)), Value::List(l)) => match l.element_type() {
            // A list that declares no element type is checked by its current elements,
            // unless it is to be stored: then it could hold anything later.
            ValueType::Any if !stored => memoized(
                (type_id(this), stored, Arc::as_ptr(l) as usize as u64),
                value,
                || l.iter().all(|e| is_memoized(expected, &e, false)),
            ),
            declared => expected.is_compatible_with(&declared),
        },
        (ValueType::Dict(Some((ek, ev))), Value::Dict(d)) => {
            if stored {
                return ek.is_compatible_with(&d.key_type()) && ev.is_compatible_with(&d.value_type());
            }
            let check = || {
                let keys = match d.key_type() {
                    ValueType::Any => d.elements().iter().all(|(k, _)| is_memoized(ek, k, false)),
                    declared => ek.is_compatible_with(&declared),
                };
                keys && match d.value_type() {
                    ValueType::Any => d.elements().iter().all(|(_, v)| is_memoized(ev, v, false)),
                    declared => ev.is_compatible_with(&declared),
                }
            };
            match (d.key_type(), d.value_type()) {
                (ValueType::Any, _) | (_, ValueType::Any) => memoized(
                    (type_id(this), stored, Arc::as_ptr(d) as usize as u64),
                    value,
                    check,
                ),
                _ => check(),
            }
        }
        _ => this.is_compatible_with(&value.value_type()),
    }
}

/// `ValueTypeExt::mismatch` (or, if `stored`, `ValueTypeExt::store_mismatch`), inside
/// an active memo (see `with_is_memo`). Only descends into a field that doesn't match,
/// so it follows a single path through the value.
fn mismatch_memoized(this: &ValueType, value: &Value, stored: bool) -> Option<String> {
    if is_memoized(this, value, stored) {
        return None;
    }
    match (this, value) {
        (ValueType::Struct(expected), Value::Struct(s)) => {
            for field in expected.fields.iter() {
                match s.get(field.name()) {
                    None => return Some(format!("missing field `{}`", field.name())),
                    Some(member) => {
                        if let Some(reason) = mismatch_memoized(&field.cell_type, &member, stored) {
                            return Some(format!("field `{}`: {}", field.name(), reason));
                        }
                    }
                }
            }
            None
        }
        _ => Some(format!(
            "expected `{}`, got `{}`",
            this.brief(),
            value.value_type().brief()
        )),
    }
}

pub fn empty_methods() -> &'static OrderedMap<AnyStr, Command> {
    static CELL: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
    CELL.get_or_init(|| OrderedMap::new())
}

/// The function signature `fields()` below dispatches through -- a `ValueType` to the
/// `&'static OrderedMap` of builtin methods for it (e.g. `ValueType::List(_)` to
/// `crate::builtins::types::list::methods()`).
pub type FieldsResolver = fn(&ValueType) -> &'static OrderedMap<AnyStr, Command>;

/// Set once, at startup, to the real per-`ValueType` method-table dispatcher -- see
/// `fields()`'s own doc comment below for why this indirection exists at all.
static FIELDS_RESOLVER: OnceLock<FieldsResolver> = OnceLock::new();

/// Installs the function `fields()` dispatches every lookup through. Called once, by
/// `crush`'s own `#[ctor] install_fields_resolver` in `builtins::types::mod`, which
/// runs before `main` (and so before any script, and before any test that needs real
/// method tables) in any binary that links that module -- not by `declare()` itself,
/// so it works even in narrow unit tests that call `.fields()` directly without ever
/// calling `builtins::declare()`. See that `#[ctor]` function's own doc comment for
/// why a static initializer is used instead of a call from `declare()`.
/// `crush-lang` can't depend on `crush`'s `builtins` crate directly (that dependency
/// runs the other way: `crush` depends on `crush-lang`, not vice versa) even though
/// resolving `$value.method()` at runtime fundamentally needs each type's real,
/// builtin-defined method table. This free function is the seam that breaks the
/// cycle: `crush-lang` only needs to know the *shape* of the dispatcher
/// (`FieldsResolver`), not the heavy `builtins` crate that implements it. A second
/// call is a harmless no-op (`OnceLock::set` on an already-set cell): every real
/// entry point calls `builtins::declare()` exactly once, but more than one test in
/// the same process might each call it again against their own fresh `Scope`.
pub fn set_fields_resolver(resolver: FieldsResolver) {
    let _ = FIELDS_RESOLVER.set(resolver);
}

impl From<ValueType> for Value {
    fn from(value: ValueType) -> Value {
        Value::Type(Arc::new(value))
    }
}

impl From<Arc<ValueType>> for Value {
    fn from(value: Arc<ValueType>) -> Value {
        Value::Type(value)
    }
}

/// `ValueTypeExt::materialize`, memoized per struct type (by address) in `memo`, so a
/// type derived from a DAG of shared structs is materialized in linear time.
fn materialize_type(
    this: &ValueType,
    memo: &mut HashMap<usize, Arc<::types::StructType>>,
) -> CrushResult<ValueType> {
    Ok(match this {
        ValueType::String
        | ValueType::Integer
        | ValueType::Time
        | ValueType::Duration
        | ValueType::Glob
        | ValueType::Regex
        | ValueType::Command
        | ValueType::File
        | ValueType::Scope
        | ValueType::Float
        | ValueType::Empty
        | ValueType::Any
        | ValueType::Binary
        | ValueType::Type
        | ValueType::Bool => this.clone(),
        ValueType::BinaryInputStream => ValueType::Binary,
        ValueType::TableInputStream(o) => ValueType::Table(ColumnType::materialize(o)?.into()),
        ValueType::TableOutputStream(_) => {
            return command_error("Can't materialize `$table_output_stream`");
        }
        // A data struct's type is its values' types, so a materialized one's fields
        // are typed as their materialized values: a stream field becomes a table.
        ValueType::Struct(st) => {
            let key = Arc::as_ptr(st) as usize;
            if let Some(done) = memo.get(&key) {
                return Ok(ValueType::Struct(done.clone()));
            }
            let fields = st
                .fields
                .iter()
                .map(|f| {
                    Ok(ColumnType::with_any(
                        f.name_any().clone(),
                        f.format,
                        materialize_type(&f.cell_type, memo)?,
                        f.help_any().clone(),
                    ))
                })
                .collect::<CrushResult<Vec<_>>>()?;
            let res = if fields == st.fields {
                st.clone()
            } else {
                Arc::new(::types::StructType::new(fields))
            };
            memo.insert(key, res.clone());
            ValueType::Struct(res)
        }
        ValueType::Table(r) => ValueType::Table(ColumnType::materialize(r)?.into()),
        ValueType::List(None) | ValueType::Dict(None) => this.clone(),
        ValueType::List(Some(l)) => ValueType::list(materialize_type(l, memo)?),
        ValueType::Dict(Some((k, v))) => {
            ValueType::dict(materialize_type(k, memo)?, materialize_type(v, memo)?)
        }
        ValueType::OneOf(types) => ValueType::OneOf(std::borrow::Cow::Owned(
            types
                .iter()
                .map(|t| materialize_type(t, memo))
                .collect::<CrushResult<Vec<_>>>()?,
        )),
    })
}

/// `ValueType` methods that need `crush`-only machinery (`Command`, `Value`, `CrushResult`,
/// the builtin type registry) and so can't live in the standalone `types` crate alongside
/// the type itself -- see that crate's docs. Call sites use these exactly like inherent
/// methods (`some_value_type.fields()`); this trait only needs to be in scope.
pub trait ValueTypeExt {
    fn fields(&self) -> &OrderedMap<AnyStr, Command>;
    fn is(&self, value: &Value) -> bool;
    /// Why `value` isn't of this type: `None` exactly when `is` is true, otherwise a
    /// description of the first failure -- for a struct type, the first required field
    /// that is missing or (recursively) mismatched.
    fn mismatch(&self, value: &Value) -> Option<String>;
    /// Whether `value` may be stored where this type is declared (an instance's field, a
    /// default, an element of a typed list or dict, a table cell, a reassigned
    /// variable, a closure parameter): like `is`, except that a list or dict is accepted
    /// by the element (key, value) types it declares, never by the elements it currently
    /// holds -- a `list $any` holding only integers isn't a `list $integer`, since a
    /// string can be pushed onto it afterwards. This is the rule closure parameters
    /// (positional, named and `@`/`@@` collectors alike, and so `new`), field
    /// assignment, `List`'s and `Dict`'s setters, `push`, a struct type's `.of`, a
    /// stream's rows and pup all use; `is` is for testing a value that isn't held (`=~`,
    /// `like`, `match`, `type.__is__`, `cast`).
    fn stores(&self, value: &Value) -> bool;
    /// Why `value` may not be stored where this type is declared: `None` exactly when
    /// `stores` is true, otherwise described as by `mismatch`.
    fn store_mismatch(&self, value: &Value) -> Option<String>;
    fn materialize(&self) -> CrushResult<ValueType>;
    fn parse(&self, s: &str) -> CrushResult<Value>;
}

impl ValueTypeExt for ValueType {
    /// Dispatches to the real per-type method table via `FIELDS_RESOLVER` -- see
    /// `set_fields_resolver`'s own doc comment for why this is an indirection rather
    /// than a direct `match` into `crate::builtins::types::*::methods()` (which is
    /// what this used to be, before the `lang`/`builtins` crate split: `crush-lang`
    /// cannot depend on `crush`'s `builtins`, so it can no longer name those
    /// functions here directly). Falls back to `empty_methods()` if nothing has
    /// called `set_fields_resolver` yet -- in practice this never happens on any
    /// real path that links `crush`'s `builtins` crate, since its `#[ctor]
    /// install_fields_resolver` always installs the resolver before anything else
    /// runs. It genuinely does happen for a binary built purely on `crush-lang`
    /// that never links `builtins` -- see this crate's own `lib.rs` doc comment.
    fn fields(&self) -> &OrderedMap<AnyStr, Command> {
        match FIELDS_RESOLVER.get() {
            Some(resolver) => resolver(self),
            None => empty_methods(),
        }
    }

    fn is(&self, value: &Value) -> bool {
        with_root(self, |this| is_memoized(this, value, false))
    }

    fn mismatch(&self, value: &Value) -> Option<String> {
        with_root(self, |this| mismatch_memoized(this, value, false))
    }

    fn stores(&self, value: &Value) -> bool {
        with_root(self, |this| is_memoized(this, value, true))
    }

    fn store_mismatch(&self, value: &Value) -> Option<String> {
        with_root(self, |this| mismatch_memoized(this, value, true))
    }

    fn materialize(&self) -> CrushResult<ValueType> {
        materialize_type(self, &mut HashMap::new())
    }

    fn parse(&self, s: &str) -> CrushResult<Value> {
        match self {
            ValueType::String => Ok(Value::from(s)),
            ValueType::Integer => match s.parse::<i128>() {
                Ok(n) => Ok(Value::Integer(n)),
                Err(e) => error(e.to_string().as_str()),
            },
            ValueType::Glob => Ok(Value::Glob(Glob::new(s).into())),
            ValueType::Regex => Ok(Value::Regex(std::sync::Arc::from((
                s.to_string(),
                crate::util::regex::new_regex(s)?,
            )))),
            ValueType::File => Ok(Value::from(pua_escape::to_path_buf(s))),
            ValueType::Float => Ok(Value::Float(s.parse::<f64>()?)),
            ValueType::Bool => Ok(Value::Bool(s.parse::<bool>()?)),
            ValueType::Empty => {
                if s.is_empty() {
                    Ok(Value::Empty)
                } else {
                    error(format!(
                        "Can't parse non-empty string `{}` into a value of type `empty`",
                        s
                    ))
                }
            }
            ValueType::OneOf(types) => {
                // An empty string is the textual form of "no value" (e.g. an empty CSV
                // cell), so a nullable type -- one whose members include `empty` --
                // always maps it to `Value::Empty`, even if another member (like
                // `string`) could also represent it.
                if s.is_empty() && types.contains(&ValueType::Empty) {
                    return Ok(Value::Empty);
                }
                for t in types.iter().filter(|t| **t != ValueType::Empty) {
                    if let Ok(v) = t.parse(s) {
                        return Ok(v);
                    }
                }
                error(format!(
                    "Can't parse string `{}` into a value of any of the types {}",
                    s,
                    types.iter().map(|t| format!("`{}`", t)).join(", ")
                ))
            }
            _ => error(format!("Can't parse string into value of type `{}`", self)),
        }
    }
}

impl Help for ValueType {
    fn signature(&self) -> String {
        format!("type {}", self)
    }

    fn short_help(&self) -> String {
        match self {
            ValueType::String => {
                "Textual data, stored as an immutable sequence of unicode code points."
            }
            ValueType::Integer => "A numeric type representing an integer number.",
            ValueType::Time => "A point in time with nanosecond precision.",
            ValueType::Duration => "A difference between two points in time.",
            ValueType::Glob => "A pattern containing wildcards.",
            ValueType::Regex => "A regular expression is an advanced pattern that can be used for matching and replacing text.",
            ValueType::Command => "A piece fo code that can be called.",
            ValueType::File => "Any type of file.",
            ValueType::TableInputStream(_) => "An input stream of table rows.",
            ValueType::TableOutputStream(_) => "An output stream of table rows.",
            ValueType::Table(_) => "A table of rows.",
            ValueType::Struct(_) => "A mapping from name to value.",
            ValueType::List(_) => "A mutable list of items, usually of the same type.",
            ValueType::Dict(_) => "A mutable mapping from one set of values to another.",
            ValueType::Scope => "A scope in the Crush namespace.",
            ValueType::Bool => "True or false.",
            ValueType::Float => {
                "A numeric type representing any number with floating point precision."
            }
            ValueType::Empty => "Nothing.",
            ValueType::Any => "Any type.",
            ValueType::BinaryInputStream => "A stream of binary data.",
            ValueType::Binary => "Binary data.",
            ValueType::Type => "A type.",
            ValueType::OneOf(types) => {
                return format!("One of {}", types.iter().map(|t| t.to_string()).join(", "));
            }
        }
        .to_string()
    }

    fn long_help(&self) -> Option<String> {
        let mut lines = vec![match self {
            ValueType::String =>
                    "A string literal is written between double quotes, e.g. `\"hello world\"`. A
string is a sequence of legal unicode characters -- nothing else can be represented, and
every crush string is guaranteed to be valid text.

Strings are immutable -- every method that looks like it modifies a string (`upper`,
`replace`, `trim`, ...) returns a new string rather than changing the receiver.

`file` and `binary` are the two other types that hold sequences of data rather than a
single scalar value, and it's worth being precise about how they differ from `string`
and from each other. A `file` represents an operating system path: a sequence of bytes
that is a legal file name, a system-dependent notion of legality that usually allows byte
sequences that aren't legal unicode (for example, a Latin-1-encoded name on a
system whose text encoding is UTF-8). A `binary` is simply a sequence of bytes with no
legality constraint at all -- the type to reach for when the data isn't necessarily text
or a path. Because \"legal file name\" and \"legal unicode text\" are overlapping but
different constraints, `string` and `file` have to be separate types: some strings can't
be legal file names (most commonly one containing a zero byte -- many operating systems
represent a path internally as a zero-terminated byte sequence, so a zero byte can never
be part of one), and some legal file names can't be represented as a string at all.

For convenience, builtin commands that expect a `file` argument also accept a `string`,
which crush converts automatically. That conversion doesn't validate the result up
front, though -- passing a string containing a zero byte is accepted silently, and only
fails once the resulting file value is actually used against the filesystem. This isn't
just an implementation shortcut: neither crush nor the computer it's running on can
actually know what does and doesn't constitute a legal file name ahead of time, because
that's up to whatever filesystem the path eventually resolves into, and that can change
from one path component to the next -- a network mount, for instance, can enforce
completely different naming rules than the local filesystem it's mounted under, and
crush has no general way to know a path crosses into one before it's used. Some
obviously-illegal names could be rejected early (a zero byte, for example, is illegal
everywhere), but the only way to be certain a given name is legal is to actually hand it
to the operating system in a real syscall. Going the other way, a `file` whose bytes
aren't valid unicode can't be losslessly converted to a `string` either; rather than
erroring, crush falls back to displaying it as the placeholder text
`<invalid filename>`.",

            ValueType::Integer =>
                    formatcp!("An integer literal is a bare number, e.g. `5` or `-3`. Underscores may
be used as digit separators to make large numbers easier to read, e.g. `1_000_000`.

A Crush integer uses signed 128 bit precision. This means that the highest number that
can be represented is {}, and the lowest is {}.

Integers are immutable values. The most similar type is `float`, used for numbers that
need a fractional part; mixing an integer and a float in an arithmetic expression
promotes the result to a float.", i128::MAX, i128::MIN),

            ValueType::Float =>
                    "A float literal is a bare number containing a decimal point, e.g. `5.0` or
`-3.25`.

A Crush float is a IEEE 754 64-bit (double precision) floating point number. Floats are
immutable values. The most similar type is `integer`; mixing the two in an arithmetic
expression promotes the result to a float.",

            ValueType::Bool => "A boolean value is one of the two literals `$true` or `$false` --
there is no other way to construct one. Booleans are immutable, and are the result type
of every comparison (`==`, `<`, ...) and logical (`and`, `or`) operator.",

            ValueType::Duration =>
                    "To create your own duration use a duration literal, an integer number combined with one of the suffixes `h`, `m`, `s`, `ms`, and `ns`. `5s` means five seconds, for example.

If you want to create a duration object with of a size not known at the point of writing the code, use the `$duration.of` method, for example

    $duration.of seconds=10

A duration instance has nanosecond precision. It is represented internally as two 64 bit numbers,
one for the number of seconds, and one for the nanosecond remainder.

durations are signed, i.e. they can be used to denote a negative span of time. Durations
are immutable values. `duration` instances are often osed together with `time` instances:
subtracting one `time` from another produces a `duration`, and a `duration` can be added
to or subtracted from a `time` instance.

In expression mode, you can multiply or divide a `duration` by an integer.",

            ValueType::Time =>
                    "To get the current time, use `$time.now`. To parse a time from text, use
`$time.parse`.

All time instances use the local time zone.

A time instance has nanosecond precision. It is represented internally as two 64 bit numbers, one
for the number of seconds since the Unix epoc, and one for the nanosecond remainder.

Times are immutable values -- arithmetic methods like adding a `duration` (using the + operator
in expression mode) return a new time rather than changing the receiver. `time` instances are
 often used together with `duration`, which is used to represent the difference between two
 points in time.",

            ValueType::Glob => "Globs are usually created by writing an unescaped string containing
a wildcard character (`*` or `?`), like `files *.toml`.

If you want to construct a new glob from a string, use the `$glob.new` command, e.g.
`$glob.new \"*.txt\"`.

Globs are immutable. The most similar type is `re`, which supports much richer
patterns at the cost of more complex syntax.",

            ValueType::Regex => "Regular expressions are usually created by writing using regexp
literal syntax, e.g. `files ^(^...$)`.

If you want to construct a new glob from a string, use the `$re.new` command, e.g.
`$re.new \"[a-z]*\\.txt\"`.

Regular expressions are immutable. The most similar type is `glob`, which supports only
simple wildcard patterns but with much simpler syntax.",

            ValueType::Command =>
                    "The most common way to create a command is a closure literal, e.g. `{echo hello}`,
or with named parameters, `{|$x| echo $x}`. Builtin commands are themselves command
values and can be captured into a variable the same way, e.g. `$e := $echo`.

A command value is immutable -- calling it runs its body, but that doesn't change the
value itself. Reassigning the variable that holds a command is a separate operation from
mutating the command.",

            ValueType::File =>
                    "A file value is usually written as a bareword or single-quoted path, e.g.
`./Cargo.toml` or `'my file.txt'` -- crush recognizes these as files rather than plain
strings based on their syntax. You can also convert an existing string explicitly, e.g.
`convert $file \"./Cargo.toml\"`.

A file value simply names a path; the value itself is immutable, though of course the
file it points at on disk can change, be created, or be removed out from under it via
methods like `remove` or commands like `$fs.mkdir`. See `help string` for exactly how
`file` differs from `string` and `binary`, the other two types that represent a sequence
of data rather than a single scalar value; `glob` is also related, matching a whole set
of paths rather than naming a single one.",

            ValueType::TableInputStream(_) =>
                    "A table_input_stream is produced by any streaming command -- for example, the
output of `files` or `seq` -- or by reading the `read` member of a pipe object (see
`(table_input_stream ...).pipe`, under `help pipe`).

It can only be traversed once: each row is consumed as it's read, so a second pass over
the same stream sees nothing. If you need to read the same rows more than once, pipe the
stream through `materialize` to turn it into a reusable `table`. `table_output_stream` is
the writable counterpart of the same rows.",

            ValueType::TableOutputStream(_) =>
                    "A table_output_stream is obtained from the `output` member of a pipe object,
created by calling `:pipe` on a `table_input_stream` type, e.g.
`$p := $($(table_input_stream value=$integer).pipe)`; `$p.output` is then a
table_output_stream that rows can be written to, and `$p.read` is the matching
table_input_stream those same rows can be read back from.

Rows are written with the `write` method (see `help $pipe.write`). The most similar type
is `table_input_stream`, its read-side counterpart.",

            ValueType::Table(_) =>
                    "A table is created by piping a table_input_stream through `materialize`, e.g.
`files | materialize`.

Unlike a table_input_stream, a table is a fixed snapshot: it can be read more than once,
indexed by row number (`$t[0]`), and asked for its length (`$t.len`) -- but it has no
methods for adding, removing, or replacing rows. The most similar type is
`table_input_stream`, the one-shot, streaming form it's materialized from.",

            ValueType::Struct(_) => "To create a simple immutable struct, use the `$struct.of` command,
e.g. `$struct.of x=1 y=2`; its fields can be read (`$s.x`) but not reassigned.

To create a mutable struct that supports inheritance and methods, use the `class`
command; instances created from a class (`$my_class.new ...`) do support field
reassignment (`$instance.x = 5`) from outside the class as well as from within its own
methods.

The most similar type is `dict`, which is also a mapping from keys to values, but with
keys chosen at runtime rather than fixed named fields, and no support for methods or
inheritance.",

            ValueType::List(_) => "Create a list with the `$list.of` command, e.g. `$list.of 1 2 3`,
or by collecting a column out of piped table input with `$list.collect`.

Lists are mutable: elements can be appended, removed, or replaced in place. The most
similar type is `table`, which is also an ordered sequence of items but where each item
is a row of several named, differently-typed columns rather than a single value.",

            ValueType::Dict(_) => "Create a dict with the `$dict.of` command, e.g.
`$dict.of a=1 b=2`, or by collecting key/value columns out of piped table input with
`$dict.collect`.

Dicts are mutable: entries can be inserted, removed, or have their value replaced in
place. The most similar type is `struct`, which is also a mapping from keys to values,
but with a fixed set of keys chosen when the struct is created rather than a dynamic,
mutable set of keys.",

            ValueType::Scope => "A scope is normally not constructed directly -- crush creates one
implicitly for the root namespace (`$global`) and for every closure or block invocation.
The scope currently executing can be obtained by calling `__current_scope__` on any
existing scope value, e.g. `$global.__current_scope__`.

Scopes are mutable: declaring a new variable (`:=`) or assignment (`=`) modifies the
scope it's declared or resolved in.",

            ValueType::Empty => "The instance of the empty type is returned by commands that don't
return any value, e.g. `echo`. There is no way to construct it directly -- it only ever
shows up as the natural result of a command that produces no output.",

            ValueType::Any => "This is a wildcard type, matching a value of any other type. It
shows up as the declared type of a column or argument that intentionally imposes no type
restriction -- it is not a type user code constructs values of directly.",

            ValueType::BinaryInputStream =>
                    "A binary_stream is obtained by reading binary data without fully loading it into
memory first, e.g. `$bin.from ./Cargo.toml`, or the `body` of an HTTP response from
`$io.http`.

Like `table_input_stream`, it can only be read once. Pipe it through `materialize` to
get a reusable `binary` value instead.",

            ValueType::Binary =>
                    "A binary value can be created by converting another value, e.g.
`convert $binary \"hi\"`, or by reading a `binary_stream` to completion with
`materialize`, e.g. `$bin.from ./Cargo.toml | materialize`.

Binary data is immutable once created, and unlike `string` or `file` it has no legality
constraint at all -- it's simply an arbitrary sequence of bytes, the type to reach for
when data isn't necessarily text or a path. See `help string` for how the three
sequence-of-data types (`string`, `file`, `binary`) differ. The most similar type is
`binary_stream`, its one-shot streaming form.",

            ValueType::Type => "A type value names one of crush's builtin types, e.g. `$string` or
`$integer`. The `typeof` command returns a value of this kind. Types are mostly used to declare
what kind of value a signature parameter or table column accepts, e.g. via `convert` or
a closure argument declaration, rather than being manipulated directly by everyday scripts.",

            ValueType::OneOf(_) => "A one_of value is constructed by calling one_of as a
command with all the types as arguments, e.g. `one_of $file $string $regex`. It's used
the same way an ordinary type is, most commonly to declare that a signature parameter
accepts any one of several types:

    $ls := {|$directory : $(one_of $file $string $re $glob)| files $directory | select file | sort $file}
",
        }.to_string()
            ];

        let mut keys: Vec<_> = self.fields().into_iter().collect();
        keys.sort_by(|x, y| x.0.cmp(&y.0));

        long_help_methods(&keys, &mut lines);
        Some(lines.join("\n"))
    }
}

fn long_help_methods(fields: &Vec<(&AnyStr, &Command)>, lines: &mut Vec<String>) {
    for (k, v) in fields {
        lines.push(format!(" * `{}` {}", k, v.short_help()));
    }
}

/// A tiny fake `FieldsResolver`, installed on demand by a handful of this crate's own
/// `#[cfg(test)]` unit tests (in `command::closure`/`completion`) that need real
/// method-table entries to exist for a few specific builtin types -- `integer.__add__`,
/// `string.format`, `duration.seconds` -- in order to exercise their actual "resolve a
/// method's output type (or existence) through `ValueType::fields()`" logic, rather
/// than weakening those tests into tautologies. In a real `crush` process this is
/// installed by `builtins::types::mod`'s `#[ctor] install_fields_resolver` instead,
/// pointing at the real, full per-type method tables -- this crate can't link that
/// (`crush` depends on `crush-lang`, not the other way around; see
/// `set_fields_resolver`'s own doc comment above), and even a dev-dependency cycle back
/// onto `crush` just for this crate's own test binary is unworkable (see this crate's
/// `Cargo.toml` for why).
#[cfg(test)]
pub(crate) mod test_support {
    use super::*;
    use crate::lang::command::OutputType::Known;
    use crate::lang::state::contexts::CommandContext;
    use signature::signature;

    // Each handler fn's own name must be the exact method name the tests look up
    // (`__add__`/`format`/`seconds`) -- `#[signature(...)]` uses the bare identifier
    // given as both the generated command's name (the `OrderedMap` key
    // `declare_method` inserts under) and the literal function it calls.

    fn __add__(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    // Declared statically (`output = Known(ValueType::Integer)`) rather than via a real
    // `dynamic_output` function, unlike the real builtin `integer.__add__` (which
    // preserves whichever numeric type its argument was actually given, via
    // `arithmetic_dynamic_output`) -- the tests that need this fake only ever resolve
    // it against an `integer` term, so a plain static `Known(Integer)` reaches the
    // exact same answer through the exact same `ValueTypeExt::fields()` ->
    // `Command::output_type()` path those tests are actually exercising.
    #[signature(__add__, output = Known(ValueType::Integer))]
    struct FakeAdd {}

    fn format(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    // Only needs to exist and be named `format` -- the tests that need this fake only
    // check that method *completion* finds it, never its output type.
    #[signature(format, output = Known(ValueType::String))]
    struct FakeFormat {}

    fn seconds(_context: CommandContext) -> CrushResult<()> {
        Ok(())
    }

    // Likewise only needs to exist and be named `seconds`.
    #[signature(seconds, output = Known(ValueType::Integer))]
    struct FakeSeconds {}

    fn resolve_fake_fields(value_type: &ValueType) -> &'static OrderedMap<AnyStr, Command> {
        static INTEGER: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
        static STRING: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
        static DURATION: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
        match value_type {
            ValueType::Integer => INTEGER.get_or_init(|| {
                let mut methods = OrderedMap::new();
                FakeAdd::declare_method(&mut methods);
                methods
            }),
            ValueType::String => STRING.get_or_init(|| {
                let mut methods = OrderedMap::new();
                FakeFormat::declare_method(&mut methods);
                methods
            }),
            ValueType::Duration => DURATION.get_or_init(|| {
                let mut methods = OrderedMap::new();
                FakeSeconds::declare_method(&mut methods);
                methods
            }),
            _ => empty_methods(),
        }
    }

    /// Installs `resolve_fake_fields` as the real dispatcher `ValueType::fields()`
    /// calls through, if nothing has installed one yet in this process (idempotent,
    /// same as `set_fields_resolver` itself). Safe to call from every test that needs
    /// it -- cargo's default multi-threaded test runner may run several of them
    /// concurrently, all racing to install the same resolver, which is harmless.
    pub(crate) fn install_fake_fields_resolver() {
        set_fields_resolver(resolve_fake_fields);
    }
}

#[cfg(test)]
mod parse_tests {
    use super::*;
    use std::borrow::Cow;

    fn check(t: &ValueType, input: &str, expected: Value) {
        match t.parse(input) {
            Ok(v) => assert!(v == expected, "parsing {:?} as {}: got {}, expected {}", input, t, v, expected),
            Err(e) => panic!("parsing {:?} as {} failed: {}", input, t, e.message()),
        }
    }

    fn parse_error(t: &ValueType, input: &str) -> String {
        match t.parse(input) {
            Ok(v) => panic!("parsing {:?} as {} should fail, got {}", input, t, v),
            Err(e) => e.message().to_string(),
        }
    }

    fn nullable(t: ValueType) -> ValueType {
        ValueType::OneOf(Cow::Owned(vec![t, ValueType::Empty]))
    }

    #[test]
    fn empty_type_parses_empty_string_to_empty() {
        check(&ValueType::Empty, "", Value::Empty);
    }

    #[test]
    fn empty_type_rejects_non_empty_string() {
        parse_error(&ValueType::Empty, "x");
    }

    #[test]
    fn nullable_integer_parses_empty_string_to_empty() {
        check(&nullable(ValueType::Integer), "", Value::Empty);
    }

    #[test]
    fn nullable_integer_parses_real_integer() {
        check(&nullable(ValueType::Integer), "42", Value::Integer(42));
    }

    #[test]
    fn nullable_float_parses_fractional_values() {
        check(&nullable(ValueType::Float), "0.42", Value::Float(0.42));
        check(&nullable(ValueType::Float), "20.5", Value::Float(20.5));
    }

    #[test]
    fn nullable_integer_rejects_garbage_naming_the_types() {
        let err = parse_error(&nullable(ValueType::Integer), "abc");
        assert!(err.contains("integer"), "{}", err);
    }

    #[test]
    fn nullable_string_prefers_empty_for_empty_cell() {
        // The `Empty` member wins for an empty cell even though `string` could also
        // represent it -- that's what makes a nullable string column round-trip.
        check(&nullable(ValueType::String), "", Value::Empty);
        check(&nullable(ValueType::String), "x", Value::from("x"));
    }

    #[test]
    fn one_of_without_empty_tries_members_in_order() {
        let t = ValueType::OneOf(Cow::Owned(vec![ValueType::Integer, ValueType::String]));
        check(&t, "7", Value::Integer(7));
        check(&t, "seven", Value::from("seven"));
        // No `Empty` member: an empty cell falls through to the members, and `string`
        // accepts it.
        check(&t, "", Value::from(""));
    }

    #[test]
    fn one_of_without_empty_errors_on_empty_cell_if_no_member_accepts_it() {
        let t = ValueType::OneOf(Cow::Owned(vec![ValueType::Integer, ValueType::Float]));
        parse_error(&t, "");
    }
}

#[cfg(test)]
mod struct_is_tests {
    use super::*;
    use crate::lang::data::list::List;
    use crate::lang::data::r#struct::Struct;

    fn sv(f: &[(&'static str, Value)]) -> Value {
        Value::Struct(Struct::new(f.to_vec(), None))
    }

    fn expect(f: &[(&'static str, ValueType)]) -> ValueType {
        ValueType::struct_of(
            &f.iter()
                .map(|(n, t)| ColumnType::new(n, t.clone(), ""))
                .collect::<Vec<_>>(),
        )
    }

    /// A materialized struct type's fields are their materialized types, as a
    /// materialized data struct's values are; a struct shared by several fields is
    /// materialized once, and one with nothing to materialize is kept as it is.
    #[test]
    fn materialize_materializes_struct_fields() {
        let stream = ValueType::TableInputStream(vec![ColumnType::new("v", ValueType::Integer, "")].into());
        let table = ValueType::Table(vec![ColumnType::new("v", ValueType::Integer, "")].into());
        let inner = expect(&[("s", stream)]);
        let outer = expect(&[("a", inner.clone()), ("b", inner), ("n", ValueType::Integer)]);
        let materialized = outer.materialize().unwrap();
        let want_inner = expect(&[("s", table)]);
        assert_eq!(
            materialized,
            expect(&[("a", want_inner.clone()), ("b", want_inner), ("n", ValueType::Integer)])
        );
        let ValueType::Struct(m) = &materialized else { panic!() };
        let (ValueType::Struct(a), ValueType::Struct(b)) = (&m.fields[0].cell_type, &m.fields[1].cell_type) else {
            panic!()
        };
        assert!(Arc::ptr_eq(a, b), "a shared struct type was materialized twice");
        let plain = expect(&[("n", ValueType::Integer)]);
        let (ValueType::Struct(before), ValueType::Struct(after)) = (&plain, &plain.materialize().unwrap()) else {
            panic!()
        };
        assert!(Arc::ptr_eq(before, after));
    }

    #[test]
    fn is_checks_required_fields_only() {
        let v = sv(&[("x", Value::Float(1.0)), ("y", Value::Float(2.0))]);
        assert!(expect(&[("x", ValueType::Float)]).is(&v));
        assert!(!expect(&[("z", ValueType::Float)]).is(&v));
        assert!(!expect(&[("x", ValueType::Integer)]).is(&v));
    }

    #[test]
    fn is_on_self_referential_struct_terminates() {
        let s = Struct::new(vec![("a", Value::Integer(1))], None);
        s.set("me", Value::Struct(s.clone())).unwrap();
        let v = Value::Struct(s);
        assert!(ValueType::empty_struct().is(&v));
        assert!(expect(&[("me", ValueType::empty_struct())]).is(&v));
        assert!(expect(&[("me", expect(&[("a", ValueType::Integer)]))]).is(&v));
    }

    #[test]
    fn any_typed_list_is_checked_per_element() {
        let l = List::new(
            ValueType::Any,
            vec![
                sv(&[("a", Value::Integer(1))]),
                sv(&[("a", Value::Integer(1)), ("b", Value::Integer(2))]),
            ],
        );
        let t = ValueType::list(expect(&[("a", ValueType::Integer)]));
        let lv: Value = l.into();
        assert!(t.is(&lv));
        if let Value::List(l) = &lv {
            l.append(&mut vec![sv(&[("b", Value::Integer(2))])]).unwrap();
        }
        assert!(!t.is(&lv));
    }

    /// Checks against equal list types inside one outer memo pin one copy of the type,
    /// not one per check, and identify its nodes once: the memo grows with the distinct
    /// types checked against, not with the number of checks.
    #[test]
    fn equal_roots_are_pinned_once() {
        let lv: Value = List::new(ValueType::Any, vec![Value::Integer(1)]).into();
        let s = expect(&[("a", ValueType::Integer)]);
        let sizes = with_is_memo(|| {
            for _ in 0..100 {
                let t = ValueType::list(ValueType::OneOf(std::borrow::Cow::Owned(vec![
                    ValueType::Integer,
                    s.clone(),
                ])));
                assert!(t.is(&lv));
                assert!(!t.stores(&lv));
            }
            memo_sizes()
        });
        assert_eq!(sizes.0, 1);
        let after_one = with_is_memo(|| {
            let t = ValueType::list(ValueType::OneOf(std::borrow::Cow::Owned(vec![
                ValueType::Integer,
                s.clone(),
            ])));
            assert!(t.is(&lv));
            memo_sizes()
        });
        assert_eq!(sizes.1, after_one.1);
        // A struct root isn't copied: its shared part is pinned by `type_id` alone.
        let sv = sv(&[("a", Value::Integer(1))]);
        assert_eq!(with_is_memo(|| {
            assert!(s.is(&sv));
            memo_sizes().0
        }), 0);
        assert_eq!(memo_sizes(), (0, 0, 0));
    }

    /// A panic inside a memo leaves it, as returning would: the depth back at zero and
    /// nothing left behind for the next check on the thread.
    #[test]
    fn a_panic_leaves_the_memo() {
        let lv: Value = List::new(ValueType::Any, vec![Value::Integer(1)]).into();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            with_is_memo(|| {
                assert!(ValueType::list(ValueType::Integer).is(&lv));
                assert!(memo_len() > 0);
                panic!("in a memo");
            })
        }));
        assert!(res.is_err());
        assert_eq!(memo_sizes(), (0, 0, 0));
        assert_eq!(memo_len(), 0);
    }

    /// Leaving the outermost memo while the memo is borrowed (so it can't be cleared
    /// then) still lowers the depth, so the next check starts a fresh memo.
    #[test]
    fn leaving_the_memo_while_it_is_borrowed_lowers_the_depth() {
        IS_MEMO.with(|m| {
            let _borrowed = m.borrow();
            with_is_memo(|| ());
        });
        assert_eq!(memo_sizes(), (0, 0, 0));
        let lv: Value = List::new(ValueType::Any, vec![Value::Integer(1)]).into();
        assert!(ValueType::list(ValueType::Integer).is(&lv));
        assert_eq!(memo_len(), 0);
    }

    /// `K` equal `list $integer` types at `K` addresses, as pup reads them (one per field
    /// that declares the type), checked in one memo against one shared `list $any` of
    /// `M` integers: the list is walked once, not `K` times -- one memo entry, keyed by
    /// the type's structure, not its address.
    #[test]
    fn equal_types_at_different_addresses_share_memo_entries() {
        const K: usize = 100;
        const M: i128 = 10_000;
        let types: Vec<ValueType> = (0..K).map(|_| ValueType::list(ValueType::Integer)).collect();
        let lv: Value = List::new(ValueType::Any, (0..M).map(Value::Integer).collect::<Vec<_>>()).into();
        let entries = with_is_memo(|| {
            assert!(types.iter().all(|t| t.is(&lv)));
            memo_len()
        });
        assert_eq!(entries, 1);
        // Equal struct types too, and the list in a field of each.
        let structs: Vec<ValueType> = types.iter().map(|t| expect(&[("l", t.clone())])).collect();
        let sv = sv(&[("l", lv.clone())]);
        let entries = with_is_memo(|| {
            assert!(structs.iter().all(|t| t.is(&sv)));
            memo_len()
        });
        assert_eq!(entries, 2);
        // Unequal types don't share an entry.
        let other = ValueType::list(ValueType::String);
        assert!(with_is_memo(|| types[0].is(&lv) && !other.is(&lv) && memo_len() == 2));
    }

    /// The memo's id of `t`, as `is` sees it.
    fn id_of(t: &ValueType) -> usize {
        with_root(t, type_id)
    }

    fn distinct_types() -> usize {
        IS_MEMO.with(|m| m.borrow().types.len())
    }

    /// Ids are exact: equal types share one, whatever their field order or addresses;
    /// types that differ only below a nested struct, or only in the kind of a table,
    /// don't.
    #[test]
    fn type_ids_are_exact() {
        let p = |n: &'static str| expect(&[(n, ValueType::Integer)]);
        let q = |n: &'static str| expect(&[("a", p(n)), ("b", ValueType::String)]);
        let q_reordered = expect(&[("b", ValueType::String), ("a", p("x"))]);
        let columns = [ColumnType::new("c", p("x"), "")];
        with_is_memo(|| {
            assert_eq!(id_of(&q("x")), id_of(&q("x")));
            assert_eq!(id_of(&q("x")), id_of(&q_reordered));
            assert_ne!(id_of(&q("x")), id_of(&q("y")));
            assert_ne!(
                id_of(&ValueType::Table(columns.as_slice().into())),
                id_of(&ValueType::TableInputStream(columns.as_slice().into())),
            );
            let shared: Arc<[ColumnType]> = columns.as_slice().into();
            assert_ne!(
                id_of(&ValueType::Table(shared.clone())),
                id_of(&ValueType::TableOutputStream(shared)),
            );
            assert_ne!(
                id_of(&ValueType::list(q("x"))),
                id_of(&ValueType::list(q("y"))),
            );
        });
    }

    /// `K` triples of struct types `{b: {a: {x_i: integer}}}` that differ only in their
    /// innermost field's name. A struct type's own `Hash` stops at a nested struct
    /// type, so all `K` outer (and middle) types hash alike; keyed by it, identifying
    /// each would compare it with every earlier one, `K^2 / 2` comparisons -- minutes
    /// for this `K`. Keyed by its fields' ids, each type is identified once.
    #[test]
    fn struct_types_differing_below_a_nested_struct_are_identified_in_linear_time() {
        const K: usize = 20_000;
        let names: Vec<String> = (0..K).map(|i| format!("x{}", i)).collect();
        let types: Vec<ValueType> = names
            .iter()
            .map(|n| {
                let p = ValueType::struct_of(&[ColumnType::new_from_string(n.clone(), ValueType::Integer, String::new())]);
                let q = expect(&[("a", p)]);
                expect(&[("b", q)])
            })
            .collect();
        let start = std::time::Instant::now();
        let (ids, distinct) = with_is_memo(|| {
            let ids: std::collections::HashSet<usize> = types.iter().map(id_of).collect();
            (ids.len(), distinct_types())
        });
        let elapsed = start.elapsed();
        assert_eq!(ids, K);
        // Three struct types per triple, and `integer`.
        assert_eq!(distinct, 3 * K + 1);
        assert!(elapsed < std::time::Duration::from_secs(10), "took {:?}", elapsed);
    }

    /// The memo keeps every type it identified by address alive while it records that
    /// address: a type checked and dropped inside one memo can't have its address reused
    /// by a different type that is then mistaken for it.
    #[test]
    fn a_dropped_type_s_address_is_never_mistaken_for_another_type() {
        let integers: Value = List::new(ValueType::Any, vec![Value::Integer(1)]).into();
        with_is_memo(|| {
            for _ in 0..1000 {
                assert!(ValueType::list(ValueType::Integer).is(&integers));
                assert!(!ValueType::list(ValueType::String).is(&integers));
                let s = expect(&[("a", ValueType::Integer)]);
                assert!(s.is(&sv(&[("a", Value::Integer(1))])));
                drop(s);
                assert!(!expect(&[("a", ValueType::String)]).is(&sv(&[("a", Value::Integer(1))])));
            }
        });
    }

    /// A shared DAG of `list $any`s, `DEPTH` deep, each holding the one below twice:
    /// `2^DEPTH` paths, but each list is checked once.
    #[test]
    fn shared_untyped_list_dag_is_checked_in_linear_time() {
        const DEPTH: usize = 64;
        let mut list: Value = List::new(ValueType::Any, vec![Value::Integer(1)]).into();
        let mut list_type = ValueType::list(ValueType::Integer);
        for _ in 0..DEPTH {
            list = List::new(ValueType::Any, vec![list.clone(), list.clone()]).into();
            list_type = ValueType::list(list_type);
        }
        assert!(list_type.is(&list));
        assert!(!ValueType::list(list_type).is(&list));
    }

    /// `stores` takes a list or dict by the element types it declares, never by what it
    /// holds right now, which could change; `is` looks at what it holds.
    #[test]
    fn stores_takes_containers_by_their_declared_types() {
        let integers = ValueType::list(ValueType::Integer);
        let untyped: Value = List::new(ValueType::Any, vec![Value::Integer(1)]).into();
        let typed: Value = List::new(ValueType::Integer, vec![Value::Integer(1)]).into();
        assert!(integers.is(&untyped));
        assert!(!integers.stores(&untyped));
        assert!(integers.stores(&typed));
        assert!(ValueType::list(ValueType::Any).stores(&typed));
        let one_of = ValueType::one_of(vec![ValueType::Integer, integers.clone()]);
        assert!(one_of.is(&untyped));
        assert!(!one_of.stores(&untyped));
        assert!(one_of.stores(&typed));
        assert!(one_of.store_mismatch(&untyped).is_some());

        let dict_type = ValueType::dict(ValueType::String, ValueType::Integer);
        let d = crate::lang::data::dict::Dict::new(ValueType::Any, ValueType::Any).unwrap();
        d.insert(Value::from("a"), Value::Integer(1)).unwrap();
        let d = Value::Dict(Arc::new(d));
        assert!(dict_type.is(&d));
        assert!(!dict_type.stores(&d));

        // Through a struct type's field, too.
        let s = sv(&[("l", untyped.clone())]);
        assert!(expect(&[("l", integers.clone())]).is(&s));
        assert!(!expect(&[("l", integers.clone())]).stores(&s));
        assert!(expect(&[("l", integers)]).store_mismatch(&s).unwrap().contains("field `l`"));
    }

    #[test]
    fn any_and_one_of_accept_structs_structurally() {
        let v = sv(&[("a", Value::Integer(1))]);
        assert!(ValueType::Any.is(&v));
        let l: Value = List::new(ValueType::Any, vec![v.clone(), v.clone()]).into();
        assert!(ValueType::list(ValueType::Any).is(&l));
        let one_of = ValueType::OneOf(std::borrow::Cow::Owned(vec![
            ValueType::Integer,
            expect(&[("a", ValueType::Integer)]),
        ]));
        assert!(one_of.is(&v));
        assert!(!one_of.is(&sv(&[("b", Value::Integer(1))])));
        assert!(one_of.is(&Value::Integer(3)));
    }
}
