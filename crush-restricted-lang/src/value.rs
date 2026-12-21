//! `RestrictedValue` and friends -- this crate's own, deliberately narrow value
//! representation, used instead of `crush_lang::value::Value` for exactly
//! the reason this crate's own top-level doc comment explains: `Value` is
//! one enum covering every value kind the language has, and using it at
//! all (even just its scalar variants) means the compiler has to generate
//! Drop/Clone code for the *whole* enum, not just the variants a native
//! command actually constructs -- and that generated code can reach
//! arbitrarily more of crush-lang (a `Dict`'s own drop glue, a `Scope`'s,
//! a `Command` closure's captured environment, ...) than a native command
//! has any business touching. `RestrictedValue` only has the variants the
//! restricted scalar allowlist already permits, so there's nothing else
//! for the compiler -- or an auditor reading this crate's own dependency
//! graph -- to reach.
//!
//! Mirrors the *shape* of `crush_lang::value::Value`/`ValueType`/
//! `data::table::{ColumnType, Row}` closely enough that porting a native
//! command's own row-building code from one to the other is mostly
//! mechanical (`Value::from(x)` becomes `RestrictedValue::from(x)`,
//! `ColumnType::new(...)` becomes `RestrictedColumnType::new(...)`), but is
//! otherwise a completely independent type with no relationship to
//! crush-lang's own type at all -- deliberately: see this file's own
//! parent doc comment for why that independence is the whole point.

use crate::errors::RestrictedError;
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
pub enum RestrictedValue {
    Integer(i128),
    Float(f64),
    Bool(bool),
    String(String),
    Duration(chrono::Duration),
    Time(chrono::DateTime<chrono::Local>),
    Glob(String),
    Binary(Vec<u8>),
    Empty,
}

impl From<i128> for RestrictedValue {
    fn from(v: i128) -> Self {
        RestrictedValue::Integer(v)
    }
}
impl From<u64> for RestrictedValue {
    fn from(v: u64) -> Self {
        RestrictedValue::Integer(v as i128)
    }
}
impl From<u32> for RestrictedValue {
    fn from(v: u32) -> Self {
        RestrictedValue::Integer(v as i128)
    }
}
impl From<i32> for RestrictedValue {
    fn from(v: i32) -> Self {
        RestrictedValue::Integer(v as i128)
    }
}
impl From<f64> for RestrictedValue {
    fn from(v: f64) -> Self {
        RestrictedValue::Float(v)
    }
}
impl From<bool> for RestrictedValue {
    fn from(v: bool) -> Self {
        RestrictedValue::Bool(v)
    }
}
impl From<&str> for RestrictedValue {
    fn from(v: &str) -> Self {
        RestrictedValue::String(v.to_string())
    }
}
impl From<String> for RestrictedValue {
    fn from(v: String) -> Self {
        RestrictedValue::String(v)
    }
}
impl From<chrono::Duration> for RestrictedValue {
    fn from(v: chrono::Duration) -> Self {
        RestrictedValue::Duration(v)
    }
}
impl From<chrono::DateTime<chrono::Local>> for RestrictedValue {
    fn from(v: chrono::DateTime<chrono::Local>) -> Self {
        RestrictedValue::Time(v)
    }
}
/// A path is a string, losslessly (see the `pua-escape` crate).
impl From<PathBuf> for RestrictedValue {
    fn from(v: PathBuf) -> Self {
        RestrictedValue::String(pua_escape::from_path_buf(v))
    }
}
impl From<Vec<u8>> for RestrictedValue {
    fn from(v: Vec<u8>) -> Self {
        RestrictedValue::Binary(v)
    }
}

/// `ValueType`'s own restricted-allowlist subset, plus `OneOf` one level
/// deep over those (exactly what a real nullable column -- e.g. `pid`,
/// `OneOf([Integer, Empty])` -- needs; see
/// `crush-restricted-lang`'s own serializer for why a *second* level of
/// nesting is never required for anything this crate's own callers
/// actually produce).
#[derive(Clone, Debug, PartialEq)]
pub enum RestrictedValueType {
    Integer,
    Float,
    Bool,
    String,
    Duration,
    Time,
    Glob,
    Binary,
    Empty,
    OneOf(Vec<RestrictedValueType>),
}

/// Mirrors `crush_lang::data::table::ColumnFormat` exactly (same wire
/// encoding, see `column_format_to_i32` in this crate's own `lib.rs`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RestrictedColumnFormat {
    None,
    Percentage,
    Temperature,
    ByteUnit,
}

/// Mirrors `crush_lang::data::table::ColumnType`'s own shape (name, cell
/// type, format) closely enough to be a drop-in replacement in a native
/// command's own column-type list.
#[derive(Clone, Debug, PartialEq)]
pub struct RestrictedColumnType {
    pub name: String,
    pub cell_type: RestrictedValueType,
    pub format: RestrictedColumnFormat,
}

impl RestrictedColumnType {
    pub fn new(name: impl Into<String>, cell_type: RestrictedValueType) -> Self {
        RestrictedColumnType {
            name: name.into(),
            cell_type,
            format: RestrictedColumnFormat::None,
        }
    }

    pub fn new_with_format(
        name: impl Into<String>,
        format: RestrictedColumnFormat,
        cell_type: RestrictedValueType,
    ) -> Self {
        RestrictedColumnType {
            name: name.into(),
            cell_type,
            format,
        }
    }
}

/// One row of a `RestrictedValue` table stream -- mirrors
/// `crush_lang::data::table::Row`'s own shape (a plain, ordered list of
/// cells, one per column).
pub type RestrictedRow = Vec<RestrictedValue>;

/// A reachable marker type purely so `#[restricted_signature(...)]`'s own
/// `Table<(Col1, Col2, ...)>` field-type syntax (see
/// `signature::restricted_signature`'s own `FieldKind::Table` doc comment)
/// actually *compiles* in a real downstream crate, not just inside that
/// macro's own, never-compiled `TokenStream` return value.
///
/// Writing `rows: crush_restricted_lang::value::Table<(String, i64)>` (the
/// same fully-qualified-path convention `chrono::Duration` already uses
/// for a `#[restricted_signature(...)]` field -- see `native-ping/src/
/// args.rs`'s own `interval: chrono::Duration` field) needs *some* real
/// type named `Table` to resolve against; without one, the macro's output
/// -- which re-splices the original field type verbatim -- fails with a
/// generic, unrelated-looking `E0425: cannot find type` error instead of
/// either compiling (primitive-only columns) or a clear `compile_error!`
/// (non-primitive columns). `PhantomData<T>` is the only member: a value
/// of this type is never actually constructed by generated code (see
/// `FieldKind::Table`'s own doc comment for why -- `RestrictedValue` has
/// no variant to bind a real wire value from yet), so this type only ever
/// needs to *exist and type-check*, never to hold or produce anything.
pub struct Table<T>(std::marker::PhantomData<T>);

/// This crate's own log-level enum -- deliberately independent of
/// `crush_lang::errors::LogLevel` (see this file's own top doc comment for
/// why this whole crate stays independent of `crush-lang`). Mapped onto
/// the wire's `model::LogLevel` (`Debug`/`Info`/`Warning`, 1:1) only at the
/// point a `Log` frame is actually written (`write_table_stream` in
/// `lib.rs`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RestrictedLogLevel {
    Debug,
    Info,
    Warning,
}

/// The payload a `restricted_table_stream`'s channel actually carries --
/// widened (from a bare `RestrictedRow`) so a native command's own
/// row-producer thread can also emit a log message or a terminal error
/// alongside its rows, exactly mirroring `crush_lang::pipe::
/// TableOutputStream`'s own ability to emit a `Row`/`Log`/an error onto the
/// same stream (see `write_table_stream` in `lib.rs`, which turns each of
/// these into the matching `TableStreamFrame` oneof arm).
#[derive(Debug)]
pub enum RestrictedStreamMessage {
    Row(RestrictedRow),
    Log { message: String, level: RestrictedLogLevel },
    Error(RestrictedError),
}

/// The producing half of a `restricted_table_stream` pair -- a native
/// command's own row-producer thread holds one of these and calls `send`
/// once per row, exactly like `crush_lang::pipe::TableOutputStream`'s own
/// `send`.
pub struct RestrictedTableOutput {
    sender: SyncSender<RestrictedStreamMessage>,
}

impl RestrictedTableOutput {
    /// `Err` means the reading side has already stopped listening (e.g. a
    /// downstream early pipeline stop) -- entirely ordinary, not a bug;
    /// see every caller's own identical comment on this exact pattern.
    pub fn send(&self, row: RestrictedRow) -> Result<(), ()> {
        self.sender.send(RestrictedStreamMessage::Row(row)).map_err(|_| ())
    }

    /// Same disconnect semantics as `send` -- see its own doc comment.
    pub fn send_log(&self, message: impl Into<String>, level: RestrictedLogLevel) -> Result<(), ()> {
        self.sender
            .send(RestrictedStreamMessage::Log { message: message.into(), level })
            .map_err(|_| ())
    }

    /// Same disconnect semantics as `send` -- see its own doc comment.
    pub fn send_error(&self, error: RestrictedError) -> Result<(), ()> {
        self.sender.send(RestrictedStreamMessage::Error(error)).map_err(|_| ())
    }
}

/// The consuming half of a `restricted_table_stream` pair -- holds the column
/// types (known upfront, needed to write the `TableStreamHeader` before
/// any row) and the receiver a native command's own response-writing code
/// drains.
pub struct RestrictedTableInput {
    pub column_types: Vec<RestrictedColumnType>,
    receiver: Receiver<RestrictedStreamMessage>,
}

impl RestrictedTableInput {
    /// `Err` on a clean, complete end of stream (the sender half dropped,
    /// i.e. the producer thread finished) -- mirrors
    /// `crush_lang::pipe::TableInputStream::recv`'s own `is_disconnected()`
    /// case, just without needing a `CrushError` to express it (this
    /// crate's own callers only ever care about "more messages" vs. "done",
    /// never about a distinguished mid-stream channel error here -- an
    /// actual producer-side error is reported through the row-producer's
    /// own `JoinHandle`, exactly like `native-procs`/`native-threads`'s own
    /// `run()` already does, *or* explicitly via `send_error`/`Error(...)`
    /// above).
    pub fn recv(&self) -> Result<RestrictedStreamMessage, ()> {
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
pub fn restricted_table_stream(column_types: Vec<RestrictedColumnType>) -> (RestrictedTableOutput, RestrictedTableInput) {
    let (sender, receiver) = sync_channel(128);
    (
        RestrictedTableOutput { sender },
        RestrictedTableInput { column_types, receiver },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn send_log_then_send_row_then_drop_recvs_in_order() {
        let (output, input) = restricted_table_stream(vec![]);
        output.send_log("careful", RestrictedLogLevel::Warning).unwrap();
        output.send(vec![]).unwrap();
        drop(output);
        assert!(matches!(input.recv(), Ok(RestrictedStreamMessage::Log { .. })));
        assert!(matches!(input.recv(), Ok(RestrictedStreamMessage::Row(_))));
        assert!(matches!(input.recv(), Err(())));
    }
}
