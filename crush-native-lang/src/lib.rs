//! A minimal, standalone value representation (see `value.rs`) plus the
//! matching implementation of crush's native-command wire protocol -- the
//! counterpart to `crush-lang/src/serialization/mod.rs`'s own "full"
//! implementation, used by `crush` itself and by any native command that
//! doesn't need to shrink its own attack surface. This crate is for the
//! other case: a setuid-eligible native command (`native-procs`,
//! `native-threads`) that should never even *construct* a
//! `crush_lang::value::Value`, let alone call its `serialize`/`deserialize`.
//!
//! # Why this exists
//!
//! `crush-lang`'s own `read_native_request_restricted` already enforces the
//! same scalar allowlist (integer/float/bool/duration/time/string/file/
//! glob/regex, no containers, no closures, no streams) -- but it does so as
//! a *post-hoc check*, after calling the fully generic `Value::deserialize`,
//! which has a match arm for every value kind that exists (`Dict`, `List`,
//! `Scope`, a `Struct` with an arbitrary `parent` chain, `Command`
//! closures, ...). That generic function is reachable code regardless of
//! which branch a given request actually takes, so link-time dead-code
//! elimination can't remove any of it from a binary that calls it even
//! once -- confirmed directly via `cargo-bloat` against `native-procs`: the
//! large majority of its own `.text` section turned out to be exactly this
//! kind of generic, always-reachable Value/serialization machinery.
//!
//! An earlier version of this crate fixed *that* specific problem (no
//! reachable call into `Value::serialize`/`deserialize`) while still
//! building its rows out of real `crush_lang::value::Value`s. That's not
//! quite enough: `Value` is one enum covering every value kind the
//! language has, so merely *naming* the type -- constructing a
//! `Value::Integer`, say -- requires the compiler to generate Drop/Clone
//! code for the whole enum, including variants (`Dict`, `Scope`, `Command`
//! closures with captured environments, ...) a native command never
//! constructs. Whether link-time optimization can *prove* every one of
//! those paths dead is an optimizer question, not a language-level
//! guarantee; whether `crush_lang::value::Value` is even *named* in this
//! crate's own source is a plain, inspectable fact. So this crate now
//! defines its own `NativeValue` (see `value.rs`) with only the variants
//! the restricted allowlist already permits, and never names
//! `crush_lang::value::Value` anywhere in its own production code at all
//! -- only in its own tests, which construct real `Value`s purely to prove
//! wire compatibility with crush-lang's own full implementation (see
//! "Wire compatibility" below), never as part of what actually ships.
//!
//! `NativeValue` (see `value.rs`) deliberately omits `regex` from that
//! allowlist, even though crush-lang's own restricted allowlist includes
//! it: a `Regex` value needs a real regex engine to validate (or to
//! actually match against, for a native command that ever did such a
//! thing), and `regex_automata`/`regex_syntax`/`aho_corasick` together
//! were confirmed via `cargo bloat` to be about a quarter of each native
//! command's own total size -- for a validation path neither
//! `native-procs` nor `native-threads` ever exercises, since neither has
//! a regex-typed column or argument at all. Omitting the variant rejects
//! a `Regex` value the same way any other disallowed kind already is.
//!
//! # Why this crate still depends on `crush-lang`, narrowly
//!
//! Just for `crush_lang::errors` (`CrushResult`/`CrushError` and the
//! `data_error`/`error`/`command_error` constructors) -- the one piece of
//! crush-lang that's genuinely type-system-adjacent rather than
//! Value-adjacent, and that every crush-lang-based crate in this workspace
//! already uses as its own error type for consistency's sake. Nothing in
//! `errors.rs` implements anything for `Value`/`Dict`/`List`/etc., so
//! depending on it carries none of the risk this crate's own top doc
//! comment above describes. `native-procs`/`native-threads` separately
//! depend on `crush-lang` too, for `native_hardening` (privilege-dropping)
//! -- also not Value-adjacent.
//!
//! # Wire compatibility
//!
//! This crate's own `model` module is `prost`-generated from the exact same
//! `crush-lang/src/crush.proto` schema crush-lang's own build compiles (see
//! this crate's `build.rs`) -- two independent sets of generated Rust
//! bindings, but byte-identical on the wire, since protobuf's wire format
//! is a function of the schema's field numbers and types, not of which
//! generated struct happens to be encoding or decoding a given message. A
//! `NativeValue` this crate serializes is byte-for-byte something
//! crush-lang's own `Value::deserialize` can already read (it's a strict
//! subset of what that function already handles); a `Value` crush-lang's
//! own serializer writes is something this crate's own restricted reader
//! will accept exactly when it's within the same allowlist, and reject
//! otherwise. This crate's own tests construct real `crush_lang::value::Value`s
//! specifically to exercise this cross-implementation compatibility --
//! that's the one place in this crate where naming `Value` is the point,
//! not a thing being avoided.
//!
//! # Scope: requests, responses, and table-stream responses
//!
//! A native command only ever *reads* a request and *writes* a response, so
//! this crate only implements those two directions for the shapes a
//! setuid-restricted command still needs:
//! - **Read**: a flat list of scalar-only named arguments (no `parent`
//!   chain -- there's nothing in this crate's own type system *to* chain)
//!   plus an optional scalar `input` value -- mirrors
//!   `read_native_request_restricted`'s own contract and byte cap exactly.
//! - **Write**: either a single scalar value, or -- the shape both
//!   `native-procs` and `native-threads` actually use -- a streamed table
//!   response (`value::NativeTableInput`): a `TableStreamHeader` naming its
//!   columns, then one `TableStreamFrame` per row as they arrive from the
//!   command's own producer thread. ("Output[s] a table stream" is this
//!   crate's own reading of that requirement: there is no wire-level
//!   distinction between `TableInputStream`/`TableOutputStream` in this
//!   protocol at all -- `StreamHeader.kind`'s `table` arm just means "a
//!   sequence of row frames follows", and the reading side, `crush` itself,
//!   always reconstructs the result as a `TableInputStream` -- something it
//!   can read from -- regardless of which one the producing side nominally
//!   had.)

pub mod value;

use crush_lang::errors::{CrushResult, data_error, error};
use model::{Element, element};
use prost::Message;
use std::io::{Read, Write};
use std::thread;
use value::{
    NativeColumnFormat, NativeColumnType, NativeRow, NativeTableInput, NativeValue, NativeValueType,
};

pub mod model {
    include!(concat!(env!("OUT_DIR"), "/model.rs"));
}

// --- framing --------------------------------------------------------------
//
// Deliberately a second, independent copy of crush-lang's own
// `write_length_delimited`/`read_length_delimited`/`ByteCappedReader`
// (`crush-lang/src/serialization/mod.rs`), not a shared helper -- see this
// module's own top doc comment for why crush-lang can't depend on this
// crate (and so can't reuse these from here) without a cycle. These are
// small (a few dozen lines total) and have no `Value` awareness at all, so
// duplicating them costs far less than the alternative of refactoring
// crush-lang's own, already-working implementation to share code with a
// crate that must stay downstream of it.

fn write_length_delimited(dest: &mut dyn Write, msg: &impl Message) -> CrushResult<()> {
    Ok(dest.write_all(&msg.encode_length_delimited_to_vec())?)
}

/// The combined byte budget `read_native_request_minimal` enforces across
/// the entire read -- the same value, and the same reasoning, as
/// `crush-lang::serialization::RESTRICTED_REQUEST_BYTE_CAP`.
const MINIMAL_REQUEST_BYTE_CAP: usize = 1024;

fn read_length_delimited<M: Message + Default>(
    src: &mut dyn Read,
    max_len: Option<usize>,
) -> CrushResult<Option<M>> {
    let mut len: u64 = 0;
    let mut shift = 0;
    let mut first_byte = [0u8; 1];
    loop {
        let n = src.read(&mut first_byte)?;
        if n == 0 {
            if shift == 0 {
                return Ok(None);
            }
            return data_error("Truncated native-wire (minimal) stream: expected more of a frame length");
        }
        len |= ((first_byte[0] & 0x7f) as u64) << shift;
        if first_byte[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    if let Some(max) = max_len {
        if len > max as u64 {
            return data_error(format!(
                "native-wire (minimal) frame length {} exceeds the {}-byte restricted-deserialization limit",
                len, max
            ));
        }
    }
    let mut buf = vec![0u8; len as usize];
    src.read_exact(&mut buf)?;
    M::decode(&buf[..])
        .map_err(|e| data_error::<()>(format!("Corrupt native-wire (minimal) frame: {}", e)).unwrap_err())
        .map(Some)
}

/// Same hard-fail-rather-than-silently-truncate `Read` wrapper as
/// crush-lang's own identically named type -- see that one's doc comment.
struct ByteCappedReader<R> {
    inner: R,
    remaining: usize,
}

impl<R: Read> ByteCappedReader<R> {
    fn new(inner: R, limit: usize) -> Self {
        ByteCappedReader { inner, remaining: limit }
    }
}

impl<R: Read> Read for ByteCappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                format!(
                    "native-wire (minimal) deserialization: exceeded the {}-byte cap",
                    MINIMAL_REQUEST_BYTE_CAP
                ),
            ));
        }
        let allowed = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..allowed])?;
        self.remaining -= n;
        Ok(n)
    }
}

// --- scalar value codec ----------------------------------------------------
//
// Each of these has exactly one match arm per `NativeValue` variant, by
// construction -- there is no "default"/fallback arm, and (unlike
// crush-lang's own `Value`) there is no *other* variant for one to even
// fall back from: `NativeValue` only has the allowlist's own members.

fn push_element(elements: &mut Vec<Element>, el: element::Element) -> usize {
    let idx = elements.len();
    elements.push(Element { element: Some(el) });
    idx
}

/// Writes a single `NativeValue` as one `Element`, returning its index.
fn serialize_scalar_element(value: &NativeValue, elements: &mut Vec<Element>) -> CrushResult<usize> {
    let el = match value {
        NativeValue::String(s) => element::Element::String(s.clone()),
        NativeValue::Glob(s) => element::Element::Glob(s.clone()),
        NativeValue::File(f) => {
            use std::os::unix::ffi::OsStrExt;
            element::Element::File(f.as_os_str().as_bytes().to_vec())
        }
        NativeValue::Float(f) => element::Element::Float(*f),
        NativeValue::Bool(b) => element::Element::Bool(*b),
        NativeValue::Empty => element::Element::Empty(false),
        NativeValue::Time(t) => element::Element::Time(
            t.timestamp_nanos_opt()
                .ok_or("native-wire (minimal): time value out of range")?,
        ),
        NativeValue::Integer(i) => {
            return Ok(push_element(
                elements,
                match i64::try_from(*i) {
                    Ok(v) => element::Element::SmallInteger(v),
                    Err(_) => element::Element::LargeInteger(i.to_string()),
                },
            ));
        }
        NativeValue::Duration(d) => {
            return Ok(push_element(
                elements,
                element::Element::Duration(model::Duration {
                    secs: d.num_seconds(),
                    nanos: d.subsec_nanos(),
                }),
            ));
        }
    };
    Ok(push_element(elements, el))
}

/// Reads a single `Element` back into a `NativeValue`, accepting exactly
/// the allowlist `serialize_scalar_element` writes. Anything else (a
/// `Dict`, `List`, `Struct`, `Closure`, `Scope`, a `Regex`, a nested
/// `Table`/`Row`/`ColumnType`, ...) has no match arm here at all and falls
/// through to the final `_ =>` rejection -- `Regex` is deliberately not
/// one of `NativeValue`'s own variants at all, see that type's own doc
/// comment for why.
fn deserialize_scalar_value(idx: usize, elements: &[Element]) -> CrushResult<NativeValue> {
    let Some(el) = elements.get(idx).and_then(|e| e.element.as_ref()) else {
        return data_error("native-wire (minimal): missing element");
    };
    match el {
        element::Element::String(s) => Ok(NativeValue::String(s.clone())),
        element::Element::Glob(v) => Ok(NativeValue::Glob(v.clone())),
        element::Element::File(f) => {
            use std::os::unix::ffi::OsStringExt;
            Ok(NativeValue::File(std::path::PathBuf::from(
                std::ffi::OsString::from_vec(f.clone()),
            )))
        }
        element::Element::Float(v) => Ok(NativeValue::Float(*v)),
        element::Element::Bool(v) => Ok(NativeValue::Bool(*v)),
        element::Element::Empty(_) => Ok(NativeValue::Empty),
        element::Element::Time(t) => {
            use chrono::TimeZone;
            Ok(NativeValue::Time(chrono::Local.timestamp_nanos(*t)))
        }
        element::Element::SmallInteger(v) => Ok(NativeValue::Integer(*v as i128)),
        element::Element::LargeInteger(s) => Ok(NativeValue::Integer(s.parse()?)),
        element::Element::Duration(d) => Ok(NativeValue::Duration(
            chrono::Duration::seconds(d.secs) + chrono::Duration::nanoseconds(d.nanos as i64),
        )),
        _ => data_error(
            "native-wire (minimal) restricted deserialization: disallowed element kind \
             (not one of integer/float/bool/duration/time/string/file/glob)",
        ),
    }
}

// --- NativeValueType / NativeColumnType / NativeRow codec (write side only) -
//
// Needed only for a table-stream *response* (native-procs/native-threads's
// own case): a `TableStreamHeader` names its columns via `ColumnType`
// elements, each of which names its own cell type via a `Type` element.
// Read-side support for any of these three is deliberately not implemented
// -- a setuid-restricted command never receives a table as an argument or
// input value, only ever sends one as its own result.

/// Writes a `NativeValueType`'s own wire encoding -- the restricted
/// allowlist's own kinds plus `OneOf` (exactly what a real column -- e.g.
/// threads' own nullable `pid` column, `OneOf([Integer, Empty])` --
/// actually needs).
fn serialize_value_type(value_type: &NativeValueType, elements: &mut Vec<Element>) -> CrushResult<usize> {
    use model::r#type::SimpleTypeKind;
    use model::r#type::Type::SimpleType;

    if let NativeValueType::OneOf(types) = value_type {
        let one_of = model::OneOf {
            types: types
                .iter()
                .map(|t| serialize_value_type(t, elements).map(|idx| idx as u64))
                .collect::<CrushResult<Vec<_>>>()?,
        };
        return Ok(push_element(
            elements,
            element::Element::Type(model::Type {
                r#type: Some(model::r#type::Type::OneOf(one_of)),
            }),
        ));
    }

    let simple = match value_type {
        NativeValueType::String => SimpleTypeKind::String,
        NativeValueType::Integer => SimpleTypeKind::Integer,
        NativeValueType::Float => SimpleTypeKind::Float,
        NativeValueType::Bool => SimpleTypeKind::Bool,
        NativeValueType::Duration => SimpleTypeKind::Duration,
        NativeValueType::Time => SimpleTypeKind::Time,
        NativeValueType::File => SimpleTypeKind::File,
        NativeValueType::Glob => SimpleTypeKind::Glob,
        NativeValueType::Empty => SimpleTypeKind::Empty,
        NativeValueType::OneOf(_) => unreachable!("handled above"),
    };
    Ok(push_element(
        elements,
        element::Element::Type(model::Type {
            r#type: Some(SimpleType(simple as i32)),
        }),
    ))
}

fn column_format_to_i32(format: NativeColumnFormat) -> i32 {
    match format {
        NativeColumnFormat::None => 0,
        NativeColumnFormat::Percentage => 1,
        NativeColumnFormat::Temperature => 2,
        NativeColumnFormat::ByteUnit => 3,
    }
}

fn serialize_column_type(column_type: &NativeColumnType, elements: &mut Vec<Element>) -> CrushResult<usize> {
    let name_idx = push_element(elements, element::Element::String(column_type.name.clone()));
    let type_idx = serialize_value_type(&column_type.cell_type, elements)?;
    Ok(push_element(
        elements,
        element::Element::ColumnType(model::ColumnType {
            name: name_idx as u64,
            r#type: type_idx as u64,
            format: column_format_to_i32(column_type.format),
        }),
    ))
}

fn serialize_row(row: &NativeRow, elements: &mut Vec<Element>) -> CrushResult<usize> {
    let mut cells = Vec::with_capacity(row.len());
    for cell in row {
        cells.push(serialize_scalar_element(cell, elements)? as u64);
    }
    Ok(push_element(elements, element::Element::Row(model::Row { cells })))
}

// --- flat named-arguments codec (read side only) ----------------------------
//
// The arguments `read_native_request_minimal` always expects: a flat list
// of (name, scalar value) pairs -- deliberately with no `parent`-chain
// concept at all (the wire-constructible parent-chain bypass crush-lang's
// own `check_restricted_arguments` guards against post hoc, see that
// function's own doc comment, simply has nothing to bypass here: this
// crate's own type system has no struct-with-parent in the first place).
fn deserialize_named_arguments(idx: usize, elements: &[Element]) -> CrushResult<Vec<(String, NativeValue)>> {
    let Some(element::Element::Struct(s)) = elements.get(idx).and_then(|e| e.element.as_ref()) else {
        return data_error("native-wire (minimal): arguments value must be a struct");
    };
    if !matches!(s.parent, None | Some(model::r#struct::Parent::HasParent(false))) {
        return data_error("native-wire (minimal): arguments struct must not have a parent");
    }
    let mut fields = Vec::with_capacity(s.members.len());
    for &member_idx in &s.members {
        let Some(element::Element::Member(member)) =
            elements.get(member_idx as usize).and_then(|e| e.element.as_ref())
        else {
            return data_error("native-wire (minimal): expected a struct member");
        };
        let Some(element::Element::String(name)) =
            elements.get(member.name as usize).and_then(|e| e.element.as_ref())
        else {
            return data_error("native-wire (minimal): expected a member name");
        };
        let value = deserialize_scalar_value(member.value as usize, elements)
            .map_err(|e| data_error::<()>(format!("argument `{}`: {}", name, e.message())).unwrap_err())?;
        fields.push((name.clone(), value));
    }
    Ok(fields)
}

// --- top-level request/response API ----------------------------------------

/// Reads a native command's own request off `source`: a `NativeCommandRequest`
/// header, a flat scalar-only named-arguments list, and -- if `has_input`
/// said so -- a single scalar `input` value. Enforces the exact same
/// restricted allowlist and combined byte cap as `crush-lang`'s own
/// `read_native_request_restricted`, structurally: every value this reads
/// goes through `deserialize_scalar_value`/`deserialize_named_arguments`,
/// neither of which has a match arm for anything beyond the allowlist, so
/// there's no separate post-hoc check to remember to run.
pub fn read_native_request_minimal(
    source: impl Read,
) -> CrushResult<(Vec<(String, NativeValue)>, Option<NativeValue>)> {
    let mut capped = ByteCappedReader::new(source, MINIMAL_REQUEST_BYTE_CAP);
    let max_len = Some(MINIMAL_REQUEST_BYTE_CAP);

    let Some(request) =
        read_length_delimited::<model::NativeCommandRequest>(&mut capped, max_len)?
    else {
        return data_error("Empty native command request");
    };

    let Some(header) = read_length_delimited::<model::StreamHeader>(&mut capped, max_len)? else {
        return data_error("Empty native-wire (minimal) stream");
    };
    if !matches!(header.kind, Some(model::stream_header::Kind::Value(_)) | None) {
        return data_error("native-wire (minimal): expected an ordinary (non-stream) arguments value");
    }
    let Some(sv) = read_length_delimited::<model::SerializedValue>(&mut capped, max_len)? else {
        return data_error("Truncated native-wire (minimal) stream: missing the arguments frame");
    };
    let arguments = deserialize_named_arguments(sv.root as usize, &sv.elements)?;

    let input = if request.has_input {
        let Some(header) = read_length_delimited::<model::StreamHeader>(&mut capped, max_len)? else {
            return data_error("Truncated native-wire (minimal) stream: missing the input value");
        };
        if !matches!(header.kind, Some(model::stream_header::Kind::Value(_)) | None) {
            return data_error("native-wire (minimal): expected an ordinary (non-stream) input value");
        }
        let Some(sv) = read_length_delimited::<model::SerializedValue>(&mut capped, max_len)? else {
            return data_error("Truncated native-wire (minimal) stream: missing the input frame");
        };
        Some(deserialize_scalar_value(sv.root as usize, &sv.elements)?)
    } else {
        None
    };

    Ok((arguments, input))
}

/// Writes a native command's own response header: on `Ok`, a
/// `NativeCommandResponse{outcome: Ok(true)}` frame and nothing else -- the
/// caller still owes the real result value, via `serialize_writer_minimal`,
/// afterward; on `Err`, the error message and nothing further.
pub fn write_native_response_minimal(result: CrushResult<()>, destination: &mut dyn Write) -> CrushResult<()> {
    match result {
        Ok(()) => {
            let response = model::NativeCommandResponse {
                outcome: Some(model::native_command_response::Outcome::Ok(true)),
            };
            write_length_delimited(destination, &response)
        }
        Err(e) => {
            let response = model::NativeCommandResponse {
                outcome: Some(model::native_command_response::Outcome::Error(e.message())),
            };
            write_length_delimited(destination, &response)
        }
    }
}

/// A handle for `serialize_writer_minimal`'s own background write (only for
/// `NativeResult::Table` -- see that function's own doc comment). `join` is
/// a no-op for every other value, since nothing was spawned.
pub struct CompletionHandle(Option<thread::JoinHandle<CrushResult<()>>>);

impl CompletionHandle {
    fn done() -> Self {
        CompletionHandle(None)
    }

    fn spawned(handle: thread::JoinHandle<CrushResult<()>>) -> Self {
        CompletionHandle(Some(handle))
    }

    pub fn join(self) -> CrushResult<()> {
        match self.0 {
            None => Ok(()),
            Some(handle) => match handle.join() {
                Ok(res) => res,
                Err(_) => error("native-wire (minimal): background writer thread panicked"),
            },
        }
    }
}

/// The shape of a native command's own successful result -- either a
/// streamed table (`native-procs`/`native-threads`'s own case) or a single
/// scalar value, kept as its own enum rather than reusing `NativeValue`
/// (which has no "this is actually a table stream" variant at all, by
/// design -- see `value.rs`'s own doc comment).
pub enum NativeResult {
    Table(NativeTableInput),
    Scalar(NativeValue),
}

/// Writes `result` to `destination`. For `NativeResult::Table` -- the one
/// shape `native-procs`/`native-threads` actually return -- writing
/// happens on a newly spawned thread, exactly like
/// `crush-lang::serialization::serialize_writer`'s own handling of a
/// `Value::TableInputStream`: a `StreamHeader{table: ...}` frame naming the
/// columns, then one `TableStreamFrame` per row as it actually arrives
/// from the stream's own producer. For `NativeResult::Scalar`, this writes
/// a single `StreamHeader{value: true}` frame followed by one
/// `SerializedValue` frame, synchronously, and returns an already-`done`
/// handle.
pub fn serialize_writer_minimal(
    result: NativeResult,
    destination: impl Write + Send + 'static,
) -> CrushResult<CompletionHandle> {
    match result {
        NativeResult::Table(stream) => {
            let handle = thread::Builder::new()
                .name("native-wire-minimal-stream-writer".to_string())
                .spawn(move || write_table_stream(stream, Box::new(destination)))?;
            Ok(CompletionHandle::spawned(handle))
        }
        NativeResult::Scalar(value) => {
            let mut destination = destination;
            let header = model::StreamHeader {
                kind: Some(model::stream_header::Kind::Value(true)),
            };
            write_length_delimited(&mut destination, &header)?;
            let mut elements = Vec::new();
            let root = serialize_scalar_element(&value, &mut elements)? as u64;
            write_length_delimited(&mut destination, &model::SerializedValue { root, elements })?;
            Ok(CompletionHandle::done())
        }
    }
}

/// `stream.recv()`'s `Err(())` is always a clean end of stream (the sender
/// half dropped) -- see `NativeTableInput::recv`'s own doc comment for why
/// this crate's own producer/consumer pair has no separate "a real error
/// occurred mid-stream" signal: a panicking producer thread is caught by
/// `run()`'s own `JoinHandle::join()` check instead (see
/// `native-procs`/`native-threads`'s own `run()`), which is what turns that
/// into a real, reported failure -- a distinction crush-lang's own
/// `TableInputStream::recv()` has to make here (`is_disconnected()`), since
/// a real crush job genuinely can send an explicit error mid-stream in a
/// way nothing in this crate's own, much narrower producer model can.
fn write_table_stream(stream: NativeTableInput, mut destination: Box<dyn Write + Send>) -> CrushResult<()> {
    let mut header_elements = Vec::new();
    let mut column_type_indices = Vec::new();
    for column_type in &stream.column_types {
        column_type_indices.push(serialize_column_type(column_type, &mut header_elements)? as u64);
    }
    let stream_header = model::StreamHeader {
        kind: Some(model::stream_header::Kind::Table(model::TableStreamHeader {
            elements: header_elements,
            column_types: column_type_indices,
        })),
    };
    write_length_delimited(destination.as_mut(), &stream_header)?;

    loop {
        let row = match stream.recv() {
            Ok(row) => row,
            Err(()) => return Ok(()),
        };
        let mut elements = Vec::new();
        let root = serialize_row(&row, &mut elements)? as u64;
        let frame = model::TableStreamFrame {
            body: Some(model::table_stream_frame::Body::Row(model::SerializedValue {
                root,
                elements,
            })),
        };
        write_length_delimited(destination.as_mut(), &frame)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crush_lang::data::r#struct::Struct;
    use crush_lang::value::{Value, ValueType};
    use std::io::Cursor;
    use value::native_table_stream;

    /// Writes a request with `write_native_request` (crush-lang's own full
    /// implementation -- standing in for the real caller, `crush` itself,
    /// which always uses that one) and reads it back with
    /// `read_native_request_minimal`, proving the two are wire-compatible
    /// for a struct of allowed scalars plus a scalar input value. This is
    /// the one test in this crate that constructs a real
    /// `crush_lang::value::Value` on purpose -- see this module's own top
    /// doc comment's "Wire compatibility" section for why.
    #[test]
    fn a_request_written_by_the_full_implementation_round_trips_through_the_minimal_reader() {
        let args = Value::Struct(Struct::new(
            vec![
                ("n", Value::from(5i128)),
                ("s", Value::from("ok")),
                ("f", Value::Float(1.5)),
                ("b", Value::Bool(true)),
                ("d", Value::from(chrono::Duration::seconds(3))),
            ],
            None,
        ));
        let input = Value::from("piped in");
        let shared = SharedBuf::new();
        crush_lang::serialization::write_native_request(args, true, &mut shared.clone()).unwrap();
        crush_lang::serialization::serialize_writer(input, shared.clone())
            .unwrap()
            .join()
            .unwrap();

        let (read_args, read_input) = read_native_request_minimal(Cursor::new(shared.take())).unwrap();
        let mut read_args = read_args;
        read_args.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(
            read_args,
            vec![
                ("b".to_string(), NativeValue::Bool(true)),
                ("d".to_string(), NativeValue::Duration(chrono::Duration::seconds(3))),
                ("f".to_string(), NativeValue::Float(1.5)),
                ("n".to_string(), NativeValue::Integer(5)),
                ("s".to_string(), NativeValue::String("ok".to_string())),
            ]
        );
        assert_eq!(read_input, Some(NativeValue::String("piped in".to_string())));
    }

    /// A struct with a `List` field passes crush-lang's own client-side
    /// binding trivially (it's a real, valid `Value`) but must still be
    /// rejected here -- the whole point of an independent, structural
    /// allowlist on the receiving side.
    #[test]
    fn a_list_argument_is_rejected() {
        let args = Value::Struct(Struct::new(
            vec![(
                "l",
                crush_lang::data::list::List::new(ValueType::Integer, vec![Value::from(1i128)]).into(),
            )],
            None,
        ));
        let mut buf = Vec::new();
        crush_lang::serialization::write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_minimal(Cursor::new(buf)).is_err());
    }

    /// Same wire-constructible parent-chain bypass crush-lang's own
    /// `check_restricted_arguments` guards against -- confirms this crate's
    /// own reader rejects it too, structurally (no match arm succeeds a
    /// struct with a parent at all).
    #[test]
    fn a_struct_with_a_parent_is_rejected() {
        let parent = Struct::new(vec![("hidden", Value::from(1i128))], None);
        let args = Value::Struct(Struct::new(vec![("n", Value::from(5i128))], Some(parent)));
        let mut buf = Vec::new();
        crush_lang::serialization::write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_minimal(Cursor::new(buf)).is_err());
    }

    #[test]
    fn a_payload_over_the_byte_cap_is_rejected() {
        let args = Value::Struct(Struct::new(vec![("s", Value::from("x".repeat(2000)))], None));
        let mut buf = Vec::new();
        crush_lang::serialization::write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_minimal(Cursor::new(buf)).is_err());
    }

    /// Writes a response with `write_native_response_minimal` +
    /// `serialize_writer_minimal` (this crate's own implementation, using
    /// its own `NativeValue`/`NativeTableInput`) and reads it back with
    /// `read_native_response` (crush-lang's own full implementation --
    /// standing in for the real reader, `crush` itself), proving the two
    /// are wire-compatible for a table-stream response -- the shape
    /// `native-procs`/`native-threads` actually return.
    #[test]
    fn a_table_stream_response_round_trips_through_the_full_reader() {
        let column_types = vec![
            NativeColumnType::new("n", NativeValueType::Integer),
            NativeColumnType::new(
                "maybe",
                NativeValueType::OneOf(vec![NativeValueType::Integer, NativeValueType::Empty]),
            ),
            NativeColumnType::new("s", NativeValueType::String),
        ];
        let (output, input) = native_table_stream(column_types);
        thread::spawn(move || {
            output
                .send(vec![
                    NativeValue::Integer(1),
                    NativeValue::Integer(2),
                    NativeValue::from("a"),
                ])
                .unwrap();
            output
                .send(vec![NativeValue::Integer(3), NativeValue::Empty, NativeValue::from("b")])
                .unwrap();
        });

        let shared = SharedBuf::new();
        write_native_response_minimal(Ok(()), &mut shared.clone()).unwrap();
        serialize_writer_minimal(NativeResult::Table(input), shared.clone())
            .unwrap()
            .join()
            .unwrap();

        let env = crush_lang::state::scope::Scope::create_root();
        let result =
            crush_lang::serialization::read_native_response(Cursor::new(shared.take()), &env).unwrap();
        let Value::TableInputStream(stream) = result else {
            panic!("expected a table_input_stream");
        };
        let row1 = stream.recv().unwrap();
        assert!(row1.cells()[0] == Value::from(1i128));
        assert!(row1.cells()[2] == Value::from("a"));
        let row2 = stream.recv().unwrap();
        assert!(row2.cells()[1] == Value::Empty);
        assert!(stream.recv().is_err());
    }

    #[test]
    fn an_error_response_round_trips() {
        let mut buf = Vec::new();
        write_native_response_minimal(crush_lang::errors::command_error("boom"), &mut buf).unwrap();
        let env = crush_lang::state::scope::Scope::create_root();
        let err = match crush_lang::serialization::read_native_response(Cursor::new(buf), &env) {
            Err(e) => e,
            Ok(_) => panic!("expected an error"),
        };
        assert_eq!(err.message(), "boom");
    }

    /// Both `serialize_writer` (the full implementation) and this crate's
    /// own `serialize_writer_minimal` need an owned `impl Write + Send +
    /// 'static` destination -- this is a `Write` destination that's both
    /// cloneable and shares the same underlying buffer across clones (via
    /// `Arc<Mutex<..>>`), the same pattern crush-lang's own equivalent test
    /// helper uses, so a single in-memory buffer can be handed to more than
    /// one owned-destination call in sequence and still land in one byte
    /// stream.
    #[derive(Clone)]
    struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn new() -> Self {
            SharedBuf(std::sync::Arc::new(std::sync::Mutex::new(Vec::new())))
        }

        fn take(&self) -> Vec<u8> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
}
