//! `NativeValue` and friends -- this crate's own, deliberately narrow value
//! representation, used instead of `crush_lang::value::Value` for exactly
//! the reason this crate's own top-level doc comment explains: `Value` is
//! one enum covering every value kind the language has, and using it at
//! all (even just its scalar variants) means the compiler has to generate
//! Drop/Clone code for the *whole* enum, not just the variants a native
//! command actually constructs -- and that generated code can reach
//! arbitrarily more of crush-lang (a `Dict`'s own drop glue, a `Scope`'s,
//! a `Command` closure's captured environment, ...) than a native command
//! has any business touching. `NativeValue` only has the variants the
//! restricted scalar allowlist already permits, so there's nothing else
//! for the compiler -- or an auditor reading this crate's own dependency
//! graph -- to reach.
//!
//! Mirrors the *shape* of `crush_lang::value::Value`/`ValueType`/
//! `data::table::{ColumnType, Row}` closely enough that porting a native
//! command's own row-building code from one to the other is mostly
//! mechanical (`Value::from(x)` becomes `NativeValue::from(x)`,
//! `ColumnType::new(...)` becomes `NativeColumnType::new(...)`), but is
//! otherwise a completely independent type with no relationship to
//! crush-lang's own type at all -- deliberately: see this file's own
//! parent doc comment for why that independence is the whole point.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};

/// A subset of `crush-lang`'s own restricted scalar allowlist
/// (`is_restricted_allowed_type`), as real Rust values, plus `Empty`
/// (needed for a nullable column, e.g. a `OneOf([Integer, Empty])` "parent
/// pid, if known" column). `Regex` is deliberately not one of these: it's
/// the one allowlist member that pulls in a real engine (`regex_automata`/
/// `regex_syntax`/`aho_corasick`) just to *validate* a pattern this crate's
/// own callers never actually construct or receive -- neither
/// `native-procs` nor `native-threads` has a regex-typed column or
/// argument at all, and that validation-only engine was ~26% of each
/// binary's own total size, confirmed directly via `cargo bloat`. Omitting
/// the variant means any value of this kind is rejected the same way any
/// other disallowed kind already is (no match arm to accept it), not
/// silently mishandled.
#[derive(Clone, Debug, PartialEq)]
pub enum NativeValue {
    Integer(i128),
    Float(f64),
    Bool(bool),
    String(String),
    Duration(chrono::Duration),
    Time(chrono::DateTime<chrono::Local>),
    File(PathBuf),
    Glob(String),
    Empty,
}

impl From<i128> for NativeValue {
    fn from(v: i128) -> Self {
        NativeValue::Integer(v)
    }
}
impl From<u64> for NativeValue {
    fn from(v: u64) -> Self {
        NativeValue::Integer(v as i128)
    }
}
impl From<u32> for NativeValue {
    fn from(v: u32) -> Self {
        NativeValue::Integer(v as i128)
    }
}
impl From<i32> for NativeValue {
    fn from(v: i32) -> Self {
        NativeValue::Integer(v as i128)
    }
}
impl From<f64> for NativeValue {
    fn from(v: f64) -> Self {
        NativeValue::Float(v)
    }
}
impl From<bool> for NativeValue {
    fn from(v: bool) -> Self {
        NativeValue::Bool(v)
    }
}
impl From<&str> for NativeValue {
    fn from(v: &str) -> Self {
        NativeValue::String(v.to_string())
    }
}
impl From<String> for NativeValue {
    fn from(v: String) -> Self {
        NativeValue::String(v)
    }
}
impl From<chrono::Duration> for NativeValue {
    fn from(v: chrono::Duration) -> Self {
        NativeValue::Duration(v)
    }
}
impl From<chrono::DateTime<chrono::Local>> for NativeValue {
    fn from(v: chrono::DateTime<chrono::Local>) -> Self {
        NativeValue::Time(v)
    }
}
impl From<PathBuf> for NativeValue {
    fn from(v: PathBuf) -> Self {
        NativeValue::File(v)
    }
}

/// `ValueType`'s own restricted-allowlist subset, plus `OneOf` one level
/// deep over those (exactly what a real nullable column -- e.g. `pid`,
/// `OneOf([Integer, Empty])` -- needs; see
/// `crush-native-lang`'s own serializer for why a *second* level of
/// nesting is never required for anything this crate's own callers
/// actually produce).
#[derive(Clone, Debug, PartialEq)]
pub enum NativeValueType {
    Integer,
    Float,
    Bool,
    String,
    Duration,
    Time,
    File,
    Glob,
    Empty,
    OneOf(Vec<NativeValueType>),
}

/// Mirrors `crush_lang::data::table::ColumnFormat` exactly (same wire
/// encoding, see `column_format_to_i32` in this crate's own `lib.rs`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum NativeColumnFormat {
    None,
    Percentage,
    Temperature,
    ByteUnit,
}

/// Mirrors `crush_lang::data::table::ColumnType`'s own shape (name, cell
/// type, format) closely enough to be a drop-in replacement in a native
/// command's own column-type list.
#[derive(Clone, Debug, PartialEq)]
pub struct NativeColumnType {
    pub name: String,
    pub cell_type: NativeValueType,
    pub format: NativeColumnFormat,
}

impl NativeColumnType {
    pub fn new(name: impl Into<String>, cell_type: NativeValueType) -> Self {
        NativeColumnType {
            name: name.into(),
            cell_type,
            format: NativeColumnFormat::None,
        }
    }

    pub fn new_with_format(
        name: impl Into<String>,
        format: NativeColumnFormat,
        cell_type: NativeValueType,
    ) -> Self {
        NativeColumnType {
            name: name.into(),
            cell_type,
            format,
        }
    }
}

/// One row of a `NativeValue` table stream -- mirrors
/// `crush_lang::data::table::Row`'s own shape (a plain, ordered list of
/// cells, one per column).
pub type NativeRow = Vec<NativeValue>;

/// The producing half of a `native_table_stream` pair -- a native
/// command's own row-producer thread holds one of these and calls `send`
/// once per row, exactly like `crush_lang::pipe::TableOutputStream`'s own
/// `send`.
pub struct NativeTableOutput {
    sender: SyncSender<NativeRow>,
}

impl NativeTableOutput {
    /// `Err` means the reading side has already stopped listening (e.g. a
    /// downstream early pipeline stop) -- entirely ordinary, not a bug;
    /// see every caller's own identical comment on this exact pattern.
    pub fn send(&self, row: NativeRow) -> Result<(), ()> {
        self.sender.send(row).map_err(|_| ())
    }
}

/// The consuming half of a `native_table_stream` pair -- holds the column
/// types (known upfront, needed to write the `TableStreamHeader` before
/// any row) and the receiver a native command's own response-writing code
/// drains.
pub struct NativeTableInput {
    pub column_types: Vec<NativeColumnType>,
    receiver: Receiver<NativeRow>,
}

impl NativeTableInput {
    /// `Err` on a clean, complete end of stream (the sender half dropped,
    /// i.e. the producer thread finished) -- mirrors
    /// `crush_lang::pipe::TableInputStream::recv`'s own `is_disconnected()`
    /// case, just without needing a `CrushError` to express it (this
    /// crate's own callers only ever care about "more rows" vs. "done",
    /// never about a distinguished mid-stream error here -- an actual
    /// producer-side error is reported through the row-producer's own
    /// `JoinHandle`, exactly like `native-procs`/`native-threads`'s own
    /// `run()` already does).
    pub fn recv(&self) -> Result<NativeRow, ()> {
        self.receiver.recv().map_err(|_| ())
    }
}

/// Same bound (128 rows) as `crush_lang::pipe::streams`'s own
/// `bounded(128)` -- for the identical reason: a real host easily has more
/// than 128 processes/threads, so an unbounded (or too-small) buffer would
/// either blow up memory or deadlock the producer against a consumer that
/// hasn't started draining yet. `std::sync::mpsc::sync_channel` is used
/// instead of `crossbeam::channel::bounded` specifically to avoid adding
/// `crossbeam` as a dependency here -- this crate's own point is to stay
/// small, and the standard library's own bounded channel is just as
/// correct for this single-producer/single-consumer use.
pub fn native_table_stream(column_types: Vec<NativeColumnType>) -> (NativeTableOutput, NativeTableInput) {
    let (sender, receiver) = sync_channel(128);
    (
        NativeTableOutput { sender },
        NativeTableInput { column_types, receiver },
    )
}
