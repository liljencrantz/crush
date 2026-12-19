use crate::any_sequence::AnySequence;
use crate::column_type::ColumnType;
use crate::struct_type::StructType;
use std::fmt::{Display, Formatter};
use std::sync::Arc;

/// All the different types a value can have.
///
/// This enum, along with `ColumnType`/`AnySequence`/`AnyStr`, lives in this standalone
/// `types` crate (rather than in the main `crush` binary crate's `lang` module, where
/// `ValueType` used to live) specifically so the `#[signature(...)]` proc macro (in the
/// `signature` crate) can depend on it too -- constructing real `ValueType` values and
/// calling their real `Display` impl *during its own compilation*, rather than only being
/// able to emit tokens that construct one later, at the `crush` crate's runtime. Methods
/// that need heavier `crush`-only machinery (`Command`, `Value`, `CrushResult`, the builtin
/// type registry, ...) are not here -- they're defined as extension traits back in `crush`
/// (see `ValueTypeExt` in `crush-lang/src/value/value_type.rs`), implemented for this same type.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug, Hash)]
pub enum ValueType {
    String,
    Integer,
    Time,
    Duration,
    Glob,
    Regex,
    Command,
    File,
    // The column lists and struct types are shared, so that cloning a type never copies
    // one: see `StructType`.
    TableInputStream(Arc<[ColumnType]>),
    TableOutputStream(Arc<[ColumnType]>),
    Table(Arc<[ColumnType]>),
    Struct(Arc<StructType>),
    /// A list type. `None` is the unparametrized type `$list`, which names no element
    /// type and accepts any list (like `list $any` does). Only a type value can be
    /// unparametrized: the type of a list value always names its element type.
    List(Option<Box<ValueType>>),
    /// A dict type: its key and value types, or `None` for the unparametrized `$dict`
    /// (see `List`). A dict type names both or neither.
    Dict(Option<(Box<ValueType>, Box<ValueType>)>),
    Scope,
    Bool,
    Float,
    Empty,
    Any,
    BinaryInputStream,
    Binary,
    Type,
    OneOf(AnySequence<ValueType>),
}

impl ValueType {
    pub fn table_input_stream(columns: &[ColumnType]) -> ValueType {
        ValueType::TableInputStream(columns.into())
    }

    /// The list type of elements of type `element`.
    pub fn list(element: ValueType) -> ValueType {
        ValueType::List(Some(Box::new(element)))
    }

    /// The dict type of keys of type `key` and values of type `value`.
    pub fn dict(key: ValueType, value: ValueType) -> ValueType {
        ValueType::Dict(Some((Box::new(key), Box::new(value))))
    }

    /// The element type of a list type, or `None` if this isn't a list type. The
    /// unparametrized `$list` gives `any`, which accepts the same lists it does.
    pub fn list_element(&self) -> Option<&ValueType> {
        match self {
            ValueType::List(Some(e)) => Some(e),
            ValueType::List(None) => Some(&ValueType::Any),
            _ => None,
        }
    }

    /// The key and value types of a dict type, or `None` if this isn't a dict type. The
    /// unparametrized `$dict` gives `any` and `any`, which accept the same dicts it does.
    pub fn dict_types(&self) -> Option<(&ValueType, &ValueType)> {
        match self {
            ValueType::Dict(Some((k, v))) => Some((k, v)),
            ValueType::Dict(None) => Some((&ValueType::Any, &ValueType::Any)),
            _ => None,
        }
    }

    pub fn one_of(options: Vec<ValueType>) -> ValueType {
        let mut res = Vec::new();
        for vt in options {
            match vt {
                ValueType::Any => return ValueType::Any,
                ValueType::OneOf(vt) => res.extend(vt.iter().cloned()),
                _ => res.push(vt),
            }
        }
        ValueType::OneOf(std::borrow::Cow::Owned(res))
    }

    /// `one_of $string $file $binary`: the type of a free-form text argument, the
    /// `Text` type of the `#[signature(...)]` macro.
    pub fn text() -> ValueType {
        ValueType::OneOf(std::borrow::Cow::Owned(vec![
            ValueType::String,
            ValueType::File,
            ValueType::Binary,
        ]))
    }

    /// Whether this is the free-form text type, `ValueType::text()` (in any order). Such
    /// an argument accepts a file, but doesn't expect one, so it isn't completed with file
    /// names unless one is already being typed.
    pub fn is_text(&self) -> bool {
        match self {
            ValueType::OneOf(types) => {
                types.len() == 3
                    && [ValueType::String, ValueType::File, ValueType::Binary]
                        .iter()
                        .all(|t| types.contains(t))
            }
            _ => false,
        }
    }

    /// The struct type with no fields, i.e. the type of `$struct`.
    pub fn empty_struct() -> ValueType {
        ValueType::Struct(Arc::new(StructType::empty()))
    }

    pub fn struct_of(fields: &[ColumnType]) -> ValueType {
        ValueType::Struct(Arc::new(StructType::new(fields.to_vec())))
    }

    /// Whether a value of type `actual` is accepted where `self` is expected.
    ///
    /// Structural: `Any` accepts everything and `OneOf` accepts what any of its members
    /// accepts; an actual `OneOf` is accepted if each of its members is. An expected struct accepts a struct that provides (in its `fields`) every
    /// field the expected one requires, by name, with a type the expected field's type
    /// accepts; extra fields are fine and order is irrelevant. `Table`,
    /// `TableInputStream` and `TableOutputStream` use the same rule over their columns.
    /// The check recurses through `List` and `Dict` element types, struct fields and
    /// columns. Everything else must be equal.
    pub fn is_compatible_with(&self, actual: &ValueType) -> bool {
        self.compatible(actual, false, &mut CompatMemo::new())
    }

    /// Like `is_compatible_with`, but for a statically known type: an `actual` that is
    /// `Any` (unknown) at any depth might fit, so it is accepted.
    pub fn may_accept(&self, actual: &ValueType) -> bool {
        self.compatible(actual, true, &mut CompatMemo::new())
    }

    fn compatible(&self, actual: &ValueType, unknown_fits: bool, memo: &mut CompatMemo) -> bool {
        if unknown_fits && matches!(actual, ValueType::Any) {
            return true;
        }
        match (self, actual) {
            (ValueType::Any, _) => true,
            // A value of a `one_of` type may be of any of its types, so each of them has
            // to be accepted (checked before an expected `one_of`, so that one `one_of`
            // accepts another whose every type is one of its own).
            // An empty `one_of` names no type at all, so only `any` accepts it (rather than
            // `all` over zero members accepting it everywhere).
            (_, ValueType::OneOf(actuals)) => {
                !actuals.is_empty() && actuals.iter().all(|a| self.compatible(a, unknown_fits, memo))
            }
            (ValueType::OneOf(types), _) => types.iter().any(|t| t.compatible(actual, unknown_fits, memo)),
            // The unparametrized `list`/`dict` is treated as `list $any`/`dict $any $any`
            // on either side.
            (ValueType::List(_), ValueType::List(_)) => self
                .list_element()
                .unwrap()
                .compatible(actual.list_element().unwrap(), unknown_fits, memo),
            (ValueType::Dict(_), ValueType::Dict(_)) => {
                let (expected_key, expected_value) = self.dict_types().unwrap();
                let (actual_key, actual_value) = actual.dict_types().unwrap();
                expected_key.compatible(actual_key, unknown_fits, memo)
                    && expected_value.compatible(actual_value, unknown_fits, memo)
            }
            (ValueType::Table(expected), ValueType::Table(actual))
            | (ValueType::TableInputStream(expected), ValueType::TableInputStream(actual))
            | (ValueType::TableOutputStream(expected), ValueType::TableOutputStream(actual)) => {
                columns_compatible(expected.iter(), actual, unknown_fits, memo)
            }
            (ValueType::Struct(expected), ValueType::Struct(actual)) => {
                // Memoized per (expected, actual) struct type by `Arc` address, so types
                // derived from DAGs of shared structs are checked in linear time.
                let key = (Arc::as_ptr(expected) as usize, Arc::as_ptr(actual) as usize);
                if let Some(&known) = memo.get(&key) {
                    return known;
                }
                let res = columns_compatible(expected.fields.iter(), &actual.fields, unknown_fits, memo);
                memo.insert(key, res);
                res
            }
            _ => self == actual,
        }
    }

    /// Whether a value of this type can be used as a `dict` key, as the field `uniq`
    /// dedups on, or wherever else Crush needs a stable `Hash`/`Eq` (e.g. pup
    /// serialization's own value-sharing dedup, `value_serializer.rs`). Deliberately
    /// kept in exact lockstep with `Value::hash`'s own panic arm
    /// (`crush-lang/src/value/mod.rs`) and with `is_comparable` below -- every type
    /// excluded here must also be excluded there, and vice versa; see `is_comparable`'s
    /// own doc comment for why the two are required to agree.
    ///
    /// Excluded: `scope`, `list`, `dict`, `command`, `struct`, `table`,
    /// `table_input_stream`, `table_output_stream`, and `binary_input_stream` --
    /// every type whose value is a mutable or by-reference container/handle rather
    /// than a fixed, self-contained piece of data. Hashing (or comparing) one of
    /// these would either have to hash/compare by reference identity (surprising:
    /// two dicts with identical contents would hash differently) or by deep content
    /// (expensive, and unstable across mutation for a *mutable* container like
    /// `dict`/`list` -- the same reason Rust's own `HashMap`/`Vec` aren't `Hash`
    /// either). `binary`, by contrast, is an immutable byte sequence, so it stays
    /// hashable/comparable like `string`.
    pub fn is_hashable(&self) -> bool {
        match self {
            ValueType::Scope
            | ValueType::List(_)
            | ValueType::Dict(_)
            | ValueType::Command
            | ValueType::BinaryInputStream
            | ValueType::TableInputStream(_)
            | ValueType::TableOutputStream(_)
            | ValueType::Struct(_)
            | ValueType::Table(_) => false,
            ValueType::OneOf(types) => types.iter().all(|t| t.is_hashable()),
            _ => true,
        }
    }

    /// Whether a value of this type can be ordered with `<`/`<=`/`>`/`>=`, or used as
    /// a `sort`-by column (see `src/builtins/stream/sort.rs`'s own validation, which
    /// rejects a non-comparable column upfront with a clear error rather than letting
    /// `Value::partial_cmp` fail later, mid-sort). Exactly the same set as
    /// `is_hashable` -- a type that can't be hashed can't be ordered either, in this
    /// language -- so a value's "not comparable" and "not hashable" never disagree;
    /// `Value::param_partial_cmp` is written to return `None` for precisely this set
    /// (plus the one dynamic exception that's a property of a specific *value*, not
    /// its type: a NaN `Float`, which `is_comparable()` can't see since it only knows
    /// the type).
    pub fn is_comparable(&self) -> bool {
        self.is_hashable()
    }

    pub fn is_parametrized(&self) -> bool {
        match self {
            ValueType::List(Some(_))
            | ValueType::Dict(Some(_))
            | ValueType::TableOutputStream(_)
            | ValueType::TableInputStream(_)
            | ValueType::Table(_)
            | ValueType::OneOf(_) => true,
            ValueType::Struct(s) => !s.is_empty(),
            _ => false,
        }
    }

    /// The rendered name of every variant that isn't parametrized (see `is_parametrized`)
    /// -- these always render as one fixed word, with no recursion into nested types, so
    /// unlike the composite variants (`List`, `Dict`, `Table*`, `OneOf`) the name can be
    /// returned as a `&'static str` with no formatting or allocation at all. `Display`
    /// below delegates to this for exactly these variants, so this is the single place
    /// that maps a simple variant to its name -- callers needing a type's name without
    /// going through `Display`/`ToString` (e.g. the `#[signature(...)]` macro's generated
    /// argument-bullet text) can call this directly and only pay for `Display`'s recursive
    /// formatting when a variant genuinely needs it.
    pub const fn simple_name(&self) -> Option<&'static str> {
        match self {
            ValueType::String => Some("string"),
            ValueType::Integer => Some("integer"),
            ValueType::Time => Some("time"),
            ValueType::Duration => Some("duration"),
            ValueType::Glob => Some("glob"),
            ValueType::Regex => Some("re"),
            ValueType::Command => Some("command"),
            ValueType::File => Some("file"),
            ValueType::Scope => Some("scope"),
            ValueType::Bool => Some("bool"),
            ValueType::Float => Some("float"),
            ValueType::Empty => Some("empty"),
            ValueType::Any => Some("any"),
            ValueType::BinaryInputStream => Some("binary_stream"),
            ValueType::Binary => Some("binary"),
            ValueType::Type => Some("type"),
            ValueType::List(None) => Some("list"),
            ValueType::Dict(None) => Some("dict"),
            ValueType::TableInputStream(_)
            | ValueType::TableOutputStream(_)
            | ValueType::Table(_)
            | ValueType::Struct(_)
            | ValueType::List(Some(_))
            | ValueType::Dict(Some(_))
            | ValueType::OneOf(_) => None,
        }
    }

    pub fn subfmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        if self.is_parametrized() {
            f.write_str("$(")?;
        } else {
            f.write_str("$")?;
        }
        self.fmt(f)?;
        if self.is_parametrized() {
            f.write_str(")")?;
        }
        Ok(())
    }
}

/// The most characters `ValueType::brief` writes before cutting a type short.
const BRIEF_LIMIT: usize = 200;

/// A `fmt::Write` that refuses to take more than `limit` bytes, so rendering a huge type
/// into it stops early instead of first producing all of it.
struct Limited {
    buf: String,
    limit: usize,
}

impl std::fmt::Write for Limited {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        if self.buf.len() + s.len() > self.limit {
            let mut end = self.limit - self.buf.len();
            while !s.is_char_boundary(end) {
                end -= 1;
            }
            self.buf.push_str(&s[..end]);
            return Err(std::fmt::Error);
        }
        self.buf.push_str(s);
        Ok(())
    }
}

/// A type as `ValueType::brief` renders it: see there.
pub struct Brief<'a> {
    value_type: &'a ValueType,
    nested: bool,
}

impl Brief<'_> {
    fn write_columns(f: &mut Formatter<'_>, columns: &[ColumnType]) -> std::fmt::Result {
        for c in columns {
            f.write_str(" ")?;
            c.name().fmt(f)?;
            f.write_str("=")?;
            Brief { value_type: &c.cell_type, nested: true }.subfmt(f)?;
        }
        Ok(())
    }

    fn subfmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let parens = self.value_type.is_parametrized()
            && !(self.nested && matches!(self.value_type, ValueType::Struct(_)));
        f.write_str(if parens { "$(" } else { "$" })?;
        self.fmt(f)?;
        if parens {
            f.write_str(")")?;
        }
        Ok(())
    }
}

impl Display for Brief<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let nested = |value_type| Brief { value_type, nested: true };
        match self.value_type {
            ValueType::Struct(_) if self.nested => f.write_str("struct"),
            ValueType::Struct(struct_type) => {
                f.write_str("struct")?;
                Brief::write_columns(f, &struct_type.fields)
            }
            ValueType::TableInputStream(columns) => {
                f.write_str("table_input_stream")?;
                Brief::write_columns(f, columns)
            }
            ValueType::TableOutputStream(columns) => {
                f.write_str("table_output_stream")?;
                Brief::write_columns(f, columns)
            }
            ValueType::Table(columns) => {
                f.write_str("table")?;
                Brief::write_columns(f, columns)
            }
            ValueType::List(Some(value_type)) => {
                f.write_str("list ")?;
                nested(value_type).subfmt(f)
            }
            ValueType::Dict(Some((key_type, value_type))) => {
                f.write_str("dict ")?;
                nested(key_type).subfmt(f)?;
                f.write_str(" ")?;
                nested(value_type).subfmt(f)
            }
            ValueType::OneOf(types) => {
                f.write_str("one_of")?;
                for t in types.iter() {
                    f.write_str(" ")?;
                    nested(t).subfmt(f)?;
                }
                Ok(())
            }
            simple => simple.fmt(f),
        }
    }
}

/// See `ValueType::brief`.
pub struct BriefDisplay<'a>(&'a ValueType);

impl Display for BriefDisplay<'_> {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        use std::fmt::Write;
        let mut out = Limited { buf: String::new(), limit: BRIEF_LIMIT };
        let complete = write!(out, "{}", Brief { value_type: self.0, nested: false }).is_ok();
        f.write_str(&out.buf)?;
        if !complete {
            f.write_str(" ...")?;
        }
        Ok(())
    }
}

impl ValueType {
    /// This type rendered for an error message: like `Display`, except that a struct type
    /// nested anywhere inside it is written as just `struct`, and the whole rendering is
    /// cut short after a couple of hundred characters. A derived type can be huge (the
    /// type of a parsed JSON document, or exponentially so for structs that share
    /// members); an error message must stay readable either way. `Display` itself (what
    /// `typeof` shows) is unchanged.
    pub fn brief(&self) -> BriefDisplay<'_> {
        BriefDisplay(self)
    }
}

type CompatMemo = std::collections::HashMap<(usize, usize), bool>;

/// Whether every `expected` column is present in `actual` by name, with a type the expected
/// column's type accepts. Linear in the number of columns: a column is first looked for at
/// its own position in `actual` (where it is when both lists come from the same
/// declaration), and only otherwise in a by-name index of `actual`, built once, on the
/// first miss.
fn columns_compatible<'a>(
    expected: impl Iterator<Item = &'a ColumnType>,
    actual: &[ColumnType],
    unknown_fits: bool,
    memo: &mut CompatMemo,
) -> bool {
    let mut index: Option<std::collections::HashMap<&str, &ColumnType>> = None;
    for (position, e) in expected.enumerate() {
        let found = match actual.get(position) {
            Some(a) if a.name() == e.name() => Some(a),
            _ => index
                .get_or_insert_with(|| {
                    let mut index = std::collections::HashMap::with_capacity(actual.len());
                    for a in actual {
                        // The first column of a name wins, as a scan would find it.
                        index.entry(a.name()).or_insert(a);
                    }
                    index
                })
                .get(e.name())
                .copied(),
        };
        if !found.is_some_and(|a| e.cell_type.compatible(&a.cell_type, unknown_fits, memo)) {
            return false;
        }
    }
    true
}

impl Display for ValueType {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        if let Some(name) = self.simple_name() {
            return f.write_str(name);
        }
        match self {
            ValueType::String
            | ValueType::Integer
            | ValueType::Time
            | ValueType::Duration
            | ValueType::Glob
            | ValueType::Regex
            | ValueType::Command
            | ValueType::File
            | ValueType::Scope
            | ValueType::Bool
            | ValueType::Float
            | ValueType::Empty
            | ValueType::Any
            | ValueType::BinaryInputStream
            | ValueType::Binary
            | ValueType::Type
            | ValueType::List(None)
            | ValueType::Dict(None) => unreachable!("simple_name() handled this variant above"),
            ValueType::TableInputStream(columns) => {
                f.write_str("table_input_stream")?;
                for i in columns.iter() {
                    f.write_str(" ")?;
                    i.fmt(f)?;
                }
                Ok(())
            }
            ValueType::TableOutputStream(columns) => {
                f.write_str("table_output_stream")?;
                for i in columns.iter() {
                    f.write_str(" ")?;
                    i.fmt(f)?;
                }
                Ok(())
            }
            ValueType::Table(columns) => {
                f.write_str("table")?;
                for i in columns.iter() {
                    f.write_str(" ")?;
                    i.fmt(f)?;
                }
                Ok(())
            }
            ValueType::Struct(struct_type) => {
                f.write_str("struct")?;
                for i in struct_type.fields.iter() {
                    f.write_str(" ")?;
                    i.fmt(f)?;
                }
                Ok(())
            }
            ValueType::List(Some(value_type)) => {
                f.write_str("list ")?;
                value_type.subfmt(f)
            }
            ValueType::Dict(Some((key_type, value_type))) => {
                f.write_str("dict ")?;
                key_type.subfmt(f)?;
                f.write_str(" ")?;
                value_type.subfmt(f)
            }
            ValueType::OneOf(types) => {
                f.write_str("one_of")?;
                for i in types.iter() {
                    f.write_str(" ")?;
                    i.subfmt(f)?;
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_recognized_in_any_order_and_nothing_else_is() {
        assert!(ValueType::text().is_text());
        assert!(ValueType::one_of(vec![ValueType::Binary, ValueType::String, ValueType::File]).is_text());
        assert!(!ValueType::File.is_text());
        assert!(!ValueType::one_of(vec![ValueType::String, ValueType::File]).is_text());
        assert!(
            !ValueType::one_of(vec![ValueType::String, ValueType::File, ValueType::Glob, ValueType::Regex])
                .is_text()
        );
        assert!(ValueType::text().is_compatible_with(&ValueType::File));
    }
    use crate::struct_type::StructType;
    use ValueType::{Any, Float, Integer, String};

    fn columns(f: &[(&'static str, ValueType)]) -> Vec<ColumnType> {
        f.iter()
            .map(|(name, t)| ColumnType::new(name, t.clone(), ""))
            .collect()
    }

    fn columns_arc(f: &[(&'static str, ValueType)]) -> Arc<[ColumnType]> {
        columns(f).into()
    }

    fn st(f: &[(&'static str, ValueType)]) -> ValueType {
        ValueType::Struct(Arc::new(StructType::new(columns(f))))
    }

    #[test]
    fn empty_one_of_is_accepted_only_by_any() {
        let empty = ValueType::OneOf(std::borrow::Cow::Owned(vec![]));
        assert!(Any.is_compatible_with(&empty));
        assert!(!Integer.is_compatible_with(&empty));
        assert!(!empty.is_compatible_with(&empty));
        assert!(!ValueType::one_of(vec![Integer, String]).is_compatible_with(&empty));
        assert!(!ValueType::list(Integer).is_compatible_with(&ValueType::list(empty.clone())));
        assert!(ValueType::list(Any).is_compatible_with(&ValueType::list(empty.clone())));
        assert!(!Integer.may_accept(&empty));
    }

    #[test]
    fn brief_renders_nested_structs_as_struct() {
        let inner = st(&[("a", Integer)]);
        let outer = st(&[("x", inner.clone()), ("l", ValueType::list(inner))]);
        assert_eq!(outer.brief().to_string(), "struct x=$struct l=$(list $struct)");
        assert_eq!(ValueType::list(Integer).brief().to_string(), "list $integer");
        assert_eq!(Integer.brief().to_string(), "integer");
    }

    #[test]
    fn brief_is_bounded() {
        let names: Vec<std::string::String> = (0..500).map(|i| format!("field{}", i)).collect();
        let wide = ValueType::Struct(Arc::new(StructType::new(
            names.iter().map(|n| ColumnType::new_from_string(n.clone(), String, "".to_string())).collect(),
        )));
        let res = wide.brief().to_string();
        assert!(res.len() <= BRIEF_LIMIT + 4, "{}", res.len());
        assert!(res.starts_with("struct field0=$string field1=$string"));
        assert!(res.ends_with(" ..."));
    }

    /// Columns are matched by name whether or not they line up by position: in order,
    /// out of order, and with the expected columns at other positions than in `actual`.
    #[test]
    fn struct_matches_fields_by_name_in_any_order() {
        let actual = st(&[("x", Float), ("y", Integer), ("z", String)]);
        assert!(st(&[("x", Float), ("y", Integer)]).is_compatible_with(&actual));
        assert!(st(&[("z", String), ("x", Float)]).is_compatible_with(&actual));
        assert!(st(&[("y", Integer)]).is_compatible_with(&actual));
        assert!(!st(&[("y", Float)]).is_compatible_with(&actual));
        assert!(!st(&[("x", Float), ("w", Float)]).is_compatible_with(&actual));
    }

    #[test]
    fn struct_accepts_superset() {
        assert!(st(&[("x", Float)]).is_compatible_with(&st(&[("x", Float), ("y", Float)])));
    }

    #[test]
    fn struct_rejects_missing_field() {
        assert!(!st(&[("x", Float)]).is_compatible_with(&st(&[("y", Float)])));
    }

    #[test]
    fn struct_rejects_wrong_field_type() {
        assert!(!st(&[("x", Float)]).is_compatible_with(&st(&[("x", Integer)])));
    }

    #[test]
    fn struct_rejects_non_struct() {
        assert!(!ValueType::empty_struct().is_compatible_with(&Integer));
    }

    #[test]
    fn empty_struct_accepts_empty_struct() {
        assert!(ValueType::empty_struct().is_compatible_with(&st(&[("x", Float)])));
        assert!(ValueType::empty_struct().is_compatible_with(&ValueType::empty_struct()));
    }

    #[test]
    fn struct_type_equality_ignores_order() {
        assert_eq!(
            st(&[("a", Integer), ("b", String)]),
            st(&[("b", String), ("a", Integer)])
        );
        assert_ne!(st(&[("a", Integer)]), st(&[("a", String)]));
    }

    #[test]
    fn struct_type_hash_ignores_order() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let hash = |t: &ValueType| {
            let mut h = DefaultHasher::new();
            t.hash(&mut h);
            h.finish()
        };
        assert_eq!(
            hash(&st(&[("a", Integer), ("b", String)])),
            hash(&st(&[("b", String), ("a", Integer)]))
        );
    }

    #[test]
    fn compatibility_recurses_through_lists() {
        let expected = ValueType::list(st(&[("x", Float)]));
        assert!(expected.is_compatible_with(&ValueType::list(st(&[("x", Float), ("y", Float)]))));
        assert!(!expected.is_compatible_with(&ValueType::list(st(&[("y", Float)]))));
    }

    #[test]
    fn compatibility_recurses_through_dicts() {
        let expected = ValueType::dict(String, st(&[("x", Float)]));
        assert!(expected.is_compatible_with(&ValueType::dict(String, st(&[("x", Float), ("y", Float)]))));
        assert!(!expected.is_compatible_with(&ValueType::dict(Integer, st(&[("x", Float)]))));
    }

    #[test]
    fn compatibility_recurses_through_table_columns() {
        let expected = ValueType::Table(columns_arc(&[("p", st(&[("x", Float)]))]));
        assert!(expected.is_compatible_with(&ValueType::Table(columns_arc(&[
            ("p", st(&[("x", Float), ("y", Float)])),
            ("q", Integer),
        ]))));
        assert!(!expected.is_compatible_with(&ValueType::Table(columns_arc(&[("q", Integer)]))));
        assert!(!expected.is_compatible_with(&ValueType::TableInputStream(columns_arc(&[(
            "p",
            st(&[("x", Float)])
        )]))));
    }

    #[test]
    fn compatibility_recurses_through_nested_struct_fields() {
        let expected = st(&[("p", st(&[("x", Float)]))]);
        assert!(expected.is_compatible_with(&st(&[("p", st(&[("x", Float), ("y", Float)]))])));
        assert!(!expected.is_compatible_with(&st(&[("p", st(&[("y", Float)]))])));
    }

    #[test]
    fn struct_type_helpers() {
        let t = StructType::new(columns(&[("len", ValueType::Command), ("x", Float)]));
        assert!(t.field("len").is_some());
        assert!(t.field("y").is_none());
        assert_eq!(StructType::empty(), StructType::default());
        assert_eq!(ValueType::struct_of(&columns(&[("x", Float)])), st(&[("x", Float)]));
    }

    #[test]
    fn an_actual_one_of_is_accepted_if_each_of_its_types_is() {
        let one_of = ValueType::one_of(vec![ValueType::Integer, ValueType::String]);
        assert!(one_of.is_compatible_with(&one_of.clone()));
        assert!(one_of.is_compatible_with(&ValueType::one_of(vec![ValueType::String])));
        let wider = ValueType::one_of(vec![ValueType::Integer, ValueType::String, ValueType::Float]);
        assert!(wider.is_compatible_with(&one_of));
        assert!(!one_of.is_compatible_with(&wider));
        assert!(!ValueType::Integer.is_compatible_with(&one_of));
        assert!(ValueType::Any.is_compatible_with(&one_of));
    }

    #[test]
    fn may_accept_treats_nested_any_as_fitting() {
        assert!(st(&[("x", Float)]).may_accept(&st(&[("x", Any)])));
        assert!(!st(&[("x", Float)]).is_compatible_with(&st(&[("x", Any)])));
        assert!(st(&[("x", Float)]).may_accept(&Any));
        assert!(!st(&[("x", Float)]).may_accept(&st(&[("x", Integer)])));
        assert!(!st(&[("x", Float)]).may_accept(&st(&[("y", Any)])));
    }

    #[test]
    fn display_renders_fields() {
        assert_eq!(ValueType::empty_struct().to_string(), "struct");
        assert_eq!(st(&[("x", Float)]).to_string(), "struct x=$float");
        assert_eq!(
            ValueType::Table(columns_arc(&[("x", Float)])).to_string(),
            "table x=$float"
        );
        assert_eq!(
            ValueType::list(st(&[("x", Float)])).to_string(),
            "list $(struct x=$float)"
        );
        assert_eq!(ValueType::list(ValueType::empty_struct()).to_string(), "list $struct");
    }

    #[test]
    fn unparametrized_list_and_dict() {
        let list = ValueType::List(None);
        let dict = ValueType::Dict(None);
        assert_eq!(list.to_string(), "list");
        assert_eq!(dict.to_string(), "dict");
        assert_eq!(list.brief().to_string(), "list");
        assert_eq!(ValueType::list(Any).to_string(), "list $any");
        assert_eq!(ValueType::dict(Any, Any).to_string(), "dict $any $any");
        assert_eq!(ValueType::list(list.clone()).to_string(), "list $list");
        assert_ne!(list, ValueType::list(Any));
        assert_ne!(dict, ValueType::dict(Any, Any));
        assert!(!list.is_parametrized());
        assert!(!dict.is_parametrized());
        assert_eq!(list.simple_name(), Some("list"));
        assert_eq!(dict.simple_name(), Some("dict"));
        // The bare type accepts any list, as `list $any` does, and is accepted where
        // `list $any` would be.
        for t in [ValueType::list(Integer), ValueType::list(Any), list.clone()] {
            assert!(list.is_compatible_with(&t));
            assert!(ValueType::list(Any).is_compatible_with(&t));
        }
        assert!(!ValueType::list(Integer).is_compatible_with(&list));
        assert!(ValueType::list(Integer).may_accept(&list));
        for t in [ValueType::dict(String, Integer), ValueType::dict(Any, Any), dict.clone()] {
            assert!(dict.is_compatible_with(&t));
            assert!(ValueType::dict(Any, Any).is_compatible_with(&t));
        }
        assert!(!ValueType::dict(String, Integer).is_compatible_with(&dict));
        assert!(!list.is_compatible_with(&dict));
        assert!(!list.is_hashable());
        assert!(!dict.is_hashable());
    }

    #[test]
    fn parametrized_and_simple_name() {
        assert!(!ValueType::empty_struct().is_parametrized());
        assert!(st(&[("x", Float)]).is_parametrized());
        assert_eq!(ValueType::empty_struct().simple_name(), None);
    }

    fn deep_dag(levels: usize, leaf: ValueType) -> ValueType {
        let mut t = st(&[("leaf", leaf)]);
        for _ in 0..levels {
            let col = ColumnType::new("x", t.clone(), "");
            let col2 = ColumnType::new("y", t, "");
            t = ValueType::Struct(Arc::new(StructType::new(vec![col, col2])));
        }
        t
    }

    #[test]
    fn deep_shared_dag_compares_in_linear_time() {
        // Built from clones, so each level shares its Arcs; independently built twins
        // share nothing with each other.
        let a = deep_dag(64, Integer);
        let b = deep_dag(64, Integer);
        assert!(a == b);
        assert!(a.is_compatible_with(&b));
        assert!(a.may_accept(&b));
        let c = deep_dag(64, Float);
        assert!(a != c);
        assert!(!a.is_compatible_with(&c));
        assert!(!a.may_accept(&c));
    }

    #[test]
    fn deep_shared_dag_hashes_in_linear_time() {
        use std::collections::hash_map::DefaultHasher;
        use std::hash::{Hash, Hasher};
        let hash = |t: &ValueType| {
            let mut h = DefaultHasher::new();
            t.hash(&mut h);
            h.finish()
        };
        // 2^64 paths: only finishes if hashing doesn't walk every one of them.
        let a = deep_dag(64, Integer);
        let b = deep_dag(64, Integer);
        assert_eq!(hash(&a), hash(&b));
        let mut set = std::collections::HashSet::new();
        set.insert(a);
        assert!(set.contains(&b));
    }
}
