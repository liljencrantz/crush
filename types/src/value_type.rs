use crate::any_sequence::AnySequence;
use crate::column_type::ColumnType;
use std::fmt::{Display, Formatter};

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
    TableInputStream(Vec<ColumnType>),
    TableOutputStream(Vec<ColumnType>),
    Table(Vec<ColumnType>),
    Struct,
    List(Box<ValueType>),
    Dict(Box<ValueType>, Box<ValueType>),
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
        ValueType::TableInputStream(columns.to_vec())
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

    pub fn is_compatible_with(&self, pattern: &ValueType) -> bool {
        match self {
            ValueType::Any => true,
            ValueType::OneOf(types) => types.iter().any(|t| t.is_compatible_with(pattern)),
            _ => self == pattern,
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
            | ValueType::Dict(_, _)
            | ValueType::Command
            | ValueType::BinaryInputStream
            | ValueType::TableInputStream(_)
            | ValueType::TableOutputStream(_)
            | ValueType::Struct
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
            ValueType::List(_)
            | ValueType::Dict(_, _)
            | ValueType::TableOutputStream(_)
            | ValueType::TableInputStream(_)
            | ValueType::Table(_)
            | ValueType::OneOf(_) => true,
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
            ValueType::Struct => Some("struct"),
            ValueType::Scope => Some("scope"),
            ValueType::Bool => Some("bool"),
            ValueType::Float => Some("float"),
            ValueType::Empty => Some("empty"),
            ValueType::Any => Some("any"),
            ValueType::BinaryInputStream => Some("binary_stream"),
            ValueType::Binary => Some("binary"),
            ValueType::Type => Some("type"),
            ValueType::TableInputStream(_)
            | ValueType::TableOutputStream(_)
            | ValueType::Table(_)
            | ValueType::List(_)
            | ValueType::Dict(_, _)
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
            | ValueType::Struct
            | ValueType::Scope
            | ValueType::Bool
            | ValueType::Float
            | ValueType::Empty
            | ValueType::Any
            | ValueType::BinaryInputStream
            | ValueType::Binary
            | ValueType::Type => unreachable!("simple_name() handled this variant above"),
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
            ValueType::List(value_type) => {
                f.write_str("list ")?;
                value_type.subfmt(f)
            }
            ValueType::Dict(key_type, value_type) => {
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
