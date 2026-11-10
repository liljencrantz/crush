use crate::any_str::AnyStr;
use crate::value_type::ValueType;
use std::fmt::{Display, Formatter};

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
// here (the same way Table excludes its own `materialized` bookkeeping flag) means two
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

impl ColumnType {
    pub fn name(&self) -> &str {
        self.name.as_ref()
    }

    pub fn help(&self) -> &str {
        self.help.as_ref()
    }

    pub fn name_any(&self) -> &AnyStr {
        &self.name
    }

    pub fn help_any(&self) -> &AnyStr {
        &self.help
    }

    /// Builds a `ColumnType` directly from already-built `AnyStr` name/help, preserving
    /// whichever `Cow` variant each one already is -- no allocation if both happen to be
    /// `Borrowed`. `name`/`help` are private fields (so a column's content can only change
    /// through these constructors, not by poking the struct directly), so this is the one
    /// way for a caller that already has an `AnyStr` in hand (rather than a `&'static str`
    /// or an owned `String`, which the other constructors take) to avoid forcing it to
    /// allocate -- used by `crush`'s `ColumnTypeExt::materialize` to clone an existing
    /// column's name/help without turning an already-static one into an owned `String`.
    pub fn with_any(name: AnyStr, format: ColumnFormat, cell_type: ValueType, help: AnyStr) -> ColumnType {
        ColumnType {
            name,
            format,
            cell_type,
            help,
        }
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
