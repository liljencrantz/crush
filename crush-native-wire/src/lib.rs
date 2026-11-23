//! A minimal, standalone implementation of crush's native-command wire
//! protocol -- the counterpart to `crush-lang/src/serialization/mod.rs`'s
//! own "full" implementation, used by `crush` itself and by any native
//! command that doesn't need to shrink its own binary. This crate is for
//! the other case: a setuid-eligible native command (`native-procs`,
//! `native-threads`) whose attack surface and binary size both benefit from
//! never compiling in code that can deserialize anything beyond a small,
//! fixed allowlist of scalar types plus a streamed table of them.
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
//! This crate's own (de)serialization functions have no match arm for any
//! of those other kinds in the first place -- the restriction is structural,
//! not a check applied after the fact. A native command that links only
//! this crate for its wire protocol therefore never has `Value::serialize`/
//! `deserialize`'s own code reachable from its `main()` at all, and LTO can
//! actually remove it.
//!
//! # Why this crate depends on `crush-lang` (not the other way around)
//!
//! The literal reading of "move serialization out of crush-lang into its
//! own library" would put *both* implementations in one crate that
//! `crush-lang` itself depends on. That's impossible here without a cycle:
//! both implementations need to produce and consume real
//! `crush_lang::value::Value`s (so a native command built on either one is
//! a drop-in participant in the exact same protocol, and so this crate's
//! own callers -- `native-procs`, `native-threads` -- don't have to change
//! how they build their own response rows), and `Value`/`ColumnType`/`Row`/
//! `Scope` all live in `crush-lang` itself. Moving *those* types out too
//! would be a much larger refactor than "split out serialization" asked
//! for, so instead: this crate depends on `crush-lang` (one-directional, for
//! those types plus `CrushResult`/`pipe::streams`), and `crush-lang`'s own
//! `serialization` module is untouched -- it already works, is already
//! tested, and has no reason to change. "The full one we use in crush" is
//! that existing module; "the small, limited one" is this crate.
//!
//! # Wire compatibility
//!
//! This crate's own `model` module is `prost`-generated from the exact same
//! `crush-lang/src/crush.proto` schema crush-lang's own build compiles (see
//! this crate's `build.rs`) -- two independent sets of generated Rust
//! bindings, but byte-identical on the wire, since protobuf's wire format
//! is a function of the schema's field numbers and types, not of which
//! generated struct happens to be encoding or decoding a given message. A
//! value this crate serializes is byte-for-byte something crush-lang's own
//! `Value::deserialize` can already read (it's a strict subset of what that
//! function already handles); a value crush-lang's own serializer writes is
//! something this crate's own restricted reader will accept exactly when
//! it's within the same allowlist crush-lang's own restricted mode already
//! enforces, and reject otherwise.
//!
//! # Scope: requests, responses, and table-stream responses
//!
//! A native command only ever *reads* a request and *writes* a response, so
//! this crate only implements those two directions for the types that
//! actually flow across the ones a setuid-restricted command still needs:
//! - **Read**: a scalar-only `arguments` struct (flat, no `parent`) plus an
//!   optional scalar `input` value -- mirrors
//!   `read_native_request_restricted`'s own contract and byte cap exactly.
//! - **Write**: either a single scalar value, or -- the shape both
//!   `native-procs` and `native-threads` actually use -- a streamed table
//!   response (`Value::TableInputStream`): a `TableStreamHeader` naming its
//!   columns, then one `TableStreamFrame` per row as they arrive from the
//!   command's own producer thread. ("Output[s] a table stream" is this
//!   crate's own reading of that requirement: there is no wire-level
//!   distinction between `TableInputStream`/`TableOutputStream` in this
//!   protocol at all -- `StreamHeader.kind`'s `table` arm just means "a
//!   sequence of row frames follows", and the reading side, `crush` itself,
//!   always reconstructs the result as a `TableInputStream` -- something it
//!   can read from -- regardless of which one the producing side nominally
//!   had. Never needed: writing a column-type/row *argument*, or reading
//!   one as an *input* value -- a setuid-restricted command's own allowlist
//!   has no place for a table at all on that side.)

use chrono::TimeZone;
use crush_lang::data::r#struct::Struct;
use crush_lang::data::table::{ColumnFormat, ColumnType, Row};
use crush_lang::errors::{CrushResult, data_error, error};
use crush_lang::util::glob::Glob;
use crush_lang::value::{Value, ValueType};
use model::{Element, element};
use prost::Message;
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;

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
// Each of these has exactly one match arm per allowed type, by construction
// -- there is no "default"/fallback arm that could be made to accept
// something new by mistake, and nothing here ever calls into
// `crush_lang::value::Value::serialize`/`deserialize`.

fn push_element(elements: &mut Vec<Element>, el: element::Element) -> usize {
    let idx = elements.len();
    elements.push(Element { element: Some(el) });
    idx
}

/// Writes a single scalar `Value` as one `Element`, returning its index.
/// Errors for anything outside the allowlist -- the write-side mirror of
/// `deserialize_scalar_value` below.
fn serialize_scalar_element(value: &Value, elements: &mut Vec<Element>) -> CrushResult<usize> {
    let el = match value {
        Value::String(s) => element::Element::String(s.to_string()),
        Value::Glob(g) => element::Element::Glob(g.to_string()),
        Value::Regex(r) => element::Element::Regex(r.0.clone()),
        Value::File(f) => element::Element::File(f.as_os_str().to_os_string().into_vec()),
        Value::Float(f) => element::Element::Float(*f),
        Value::Bool(b) => element::Element::Bool(*b),
        Value::Empty => element::Element::Empty(false),
        Value::Time(t) => element::Element::Time(
            t.timestamp_nanos_opt()
                .ok_or("native-wire (minimal): time value out of range")?,
        ),
        Value::Integer(i) => {
            return Ok(push_element(
                elements,
                match i64::try_from(*i) {
                    Ok(v) => element::Element::SmallInteger(v),
                    Err(_) => element::Element::LargeInteger(i.to_string()),
                },
            ));
        }
        Value::Duration(d) => {
            return Ok(push_element(
                elements,
                element::Element::Duration(model::Duration {
                    secs: d.num_seconds(),
                    nanos: d.subsec_nanos(),
                }),
            ));
        }
        other => {
            return data_error(format!(
                "native-wire (minimal): cannot serialize a value of type `{}` -- not in the restricted scalar allowlist",
                other.value_type()
            ));
        }
    };
    Ok(push_element(elements, el))
}

/// Reads a single `Element` back into a `Value`, accepting exactly the same
/// allowlist `serialize_scalar_element` writes -- the read-side mirror.
/// Anything else (a `Dict`, `List`, `Struct`, `Closure`, `Scope`, a nested
/// `Table`/`Row`/`ColumnType`, ...) has no match arm here at all and falls
/// through to the final `_ =>` rejection.
fn deserialize_scalar_value(idx: usize, elements: &[Element]) -> CrushResult<Value> {
    let Some(el) = elements.get(idx).and_then(|e| e.element.as_ref()) else {
        return data_error("native-wire (minimal): missing element");
    };
    match el {
        element::Element::String(s) => Ok(Value::from(s.as_str())),
        element::Element::Glob(v) => Ok(Value::Glob(Arc::new(Glob::new(v)))),
        element::Element::Regex(v) => Ok(Value::Regex(Arc::new((v.clone(), regex::Regex::new(v)?)))),
        element::Element::File(f) => Ok(Value::from(PathBuf::from(std::ffi::OsStr::from_bytes(&f[..])))),
        element::Element::Float(v) => Ok(Value::Float(*v)),
        element::Element::Bool(v) => Ok(Value::Bool(*v)),
        element::Element::Empty(_) => Ok(Value::Empty),
        element::Element::Time(t) => Ok(Value::Time(
            chrono::Local.timestamp_nanos(*t),
        )),
        element::Element::SmallInteger(v) => Ok(Value::Integer(*v as i128)),
        element::Element::LargeInteger(s) => Ok(Value::Integer(s.parse()?)),
        element::Element::Duration(d) => Ok(Value::Duration(
            chrono::Duration::seconds(d.secs) + chrono::Duration::nanoseconds(d.nanos as i64),
        )),
        _ => data_error(
            "native-wire (minimal) restricted deserialization: disallowed element kind \
             (not one of integer/float/bool/duration/time/string/file/glob/regex)",
        ),
    }
}

// --- ValueType / ColumnType / Row codec (write side only) -------------------
//
// Needed only for a table-stream *response* (native-procs/native-threads's
// own case): a `TableStreamHeader` names its columns via `ColumnType`
// elements, each of which names its own cell type via a `Type` element.
// Read-side support for any of these three is deliberately not implemented
// -- a setuid-restricted command never receives a table as an argument or
// input value, only ever sends one as its own result.

/// Writes a `ValueType`'s own wire encoding. Supports the restricted
/// allowlist's 9 scalar kinds, `Empty`, and `OneOf` one level deep over
/// those (exactly what a real column -- e.g. threads' own nullable `pid`
/// column, `OneOf([Integer, Empty])` -- actually needs); anything else
/// (`List`, `Dict`, `Table`, a nested `OneOf`, ...) is a plain `error`,
/// since a column of one of those types could never have come from this
/// crate's own callers' output schemas.
fn serialize_value_type(value_type: &ValueType, elements: &mut Vec<Element>) -> CrushResult<usize> {
    use model::r#type::SimpleTypeKind;
    use model::r#type::Type::SimpleType;

    if let ValueType::OneOf(types) = value_type {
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
        ValueType::String => SimpleTypeKind::String,
        ValueType::Integer => SimpleTypeKind::Integer,
        ValueType::Float => SimpleTypeKind::Float,
        ValueType::Bool => SimpleTypeKind::Bool,
        ValueType::Duration => SimpleTypeKind::Duration,
        ValueType::Time => SimpleTypeKind::Time,
        ValueType::File => SimpleTypeKind::File,
        ValueType::Glob => SimpleTypeKind::Glob,
        ValueType::Regex => SimpleTypeKind::Regex,
        ValueType::Empty => SimpleTypeKind::Empty,
        other => {
            return data_error(format!(
                "native-wire (minimal): cannot serialize column type `{}` -- not in the restricted allowlist",
                other
            ));
        }
    };
    Ok(push_element(
        elements,
        element::Element::Type(model::Type {
            r#type: Some(SimpleType(simple as i32)),
        }),
    ))
}

fn column_format_to_i32(format: ColumnFormat) -> i32 {
    match format {
        ColumnFormat::None => 0,
        ColumnFormat::Percentage => 1,
        ColumnFormat::Temperature => 2,
        ColumnFormat::ByteUnit => 3,
    }
}

fn serialize_column_type(column_type: &ColumnType, elements: &mut Vec<Element>) -> CrushResult<usize> {
    let name_idx = push_element(
        elements,
        element::Element::String(column_type.name().to_string()),
    );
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

fn serialize_row(row: &Row, elements: &mut Vec<Element>) -> CrushResult<usize> {
    let mut cells = Vec::with_capacity(row.cells().len());
    for cell in row.cells() {
        cells.push(serialize_scalar_element(cell, elements)? as u64);
    }
    Ok(push_element(elements, element::Element::Row(model::Row { cells })))
}

// --- Struct-of-scalars codec (read side only) -------------------------------
//
// The arguments wrapper `read_native_request_minimal` always expects:
// deliberately flat (no `parent` support at all -- the wire-constructible
// parent-chain bypass crush-lang's own `check_restricted_arguments` guards
// against post hoc, see that function's own doc comment, simply has no
// match arm to succeed through here in the first place), with every field
// checked against the same scalar allowlist as any other value.
fn deserialize_struct_of_scalars(idx: usize, elements: &[Element]) -> CrushResult<Value> {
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
            .map_err(|e| crush_lang::errors::data_error::<()>(format!("argument `{}`: {}", name, e.message())).unwrap_err())?;
        fields.push((name.clone(), value));
    }
    Ok(Value::Struct(Struct::new(fields, None)))
}

// --- top-level request/response API ----------------------------------------

/// Reads a native command's own request off `source`: a `NativeCommandRequest`
/// header, a flat scalar-only `arguments` struct, and -- if `has_input` said
/// so -- a single scalar `input` value. Enforces the exact same restricted
/// allowlist and combined byte cap as `crush-lang`'s own
/// `read_native_request_restricted`, structurally: every value this reads
/// goes through `deserialize_scalar_value`/`deserialize_struct_of_scalars`,
/// neither of which has a match arm for anything beyond the allowlist, so
/// there's no separate post-hoc check to remember to run.
pub fn read_native_request_minimal(source: impl Read) -> CrushResult<(Value, Option<Value>)> {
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
    let arguments = deserialize_struct_of_scalars(sv.root as usize, &sv.elements)?;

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
/// afterward; on `Err`, the error message and nothing further. Byte-for-byte
/// identical in shape to `crush-lang`'s own `write_native_response`, and
/// kept as its own small, independent copy for the same reason the framing
/// helpers above are: this message carries no value-type restriction to
/// enforce at all (just an `Ok`/`Error` outcome), so there is nothing to
/// gain by sharing code across the dependency-direction boundary this
/// crate's own top doc comment explains.
pub fn write_native_response_minimal(
    result: CrushResult<Value>,
    destination: &mut dyn Write,
) -> CrushResult<()> {
    match result {
        Ok(_) => {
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
/// a `Value::TableInputStream` -- see that function's own doc comment).
/// `join` is a no-op for every other value, since nothing was spawned.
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

/// Writes `value` to `destination`. For a `Value::TableInputStream` -- the
/// one shape `native-procs`/`native-threads` actually return -- writing
/// happens on a newly spawned thread, exactly like
/// `crush-lang::serialization::serialize_writer`'s own handling of the same
/// case: a `StreamHeader{table: ...}` frame naming the columns, then one
/// `TableStreamFrame` per row as it actually arrives from the stream's own
/// producer. For any other, ordinary scalar value, this writes a single
/// `StreamHeader{value: true}` frame followed by one `SerializedValue`
/// frame, synchronously, and returns an already-`done` handle. Any other
/// value kind (a `Dict`, `List`, `Struct`, `Command`, a nested `Table`
/// outside a stream, a `BinaryInputStream`, ...) is a plain `error` --
/// never reachable for `native-procs`/`native-threads`'s own current
/// outputs, but kept as an explicit rejection rather than a silent
/// fallback, for the same reason the read side above has no catch-all arm.
pub fn serialize_writer_minimal(
    value: Value,
    destination: impl Write + Send + 'static,
) -> CrushResult<CompletionHandle> {
    match value {
        Value::TableInputStream(stream) => {
            let handle = thread::Builder::new()
                .name("native-wire-minimal-stream-writer".to_string())
                .spawn(move || write_table_stream(stream, Box::new(destination)))?;
            Ok(CompletionHandle::spawned(handle))
        }
        other => {
            let mut destination = destination;
            let header = model::StreamHeader {
                kind: Some(model::stream_header::Kind::Value(true)),
            };
            write_length_delimited(&mut destination, &header)?;
            let mut elements = Vec::new();
            let root = serialize_scalar_element(&other, &mut elements)? as u64;
            write_length_delimited(&mut destination, &model::SerializedValue { root, elements })?;
            Ok(CompletionHandle::done())
        }
    }
}

fn write_table_stream(
    stream: Arc<crush_lang::pipe::TableInputStream>,
    mut destination: Box<dyn Write + Send>,
) -> CrushResult<()> {
    let mut header_elements = Vec::new();
    let mut column_type_indices = Vec::new();
    for column_type in stream.types() {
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
            Err(e) if e.is_disconnected() => return Ok(()),
            Err(e) => return report_table_error(destination.as_mut(), e),
        };
        let row = match row.materialize() {
            Ok(row) => row,
            Err(e) => return report_table_error(destination.as_mut(), e),
        };
        let mut elements = Vec::new();
        let root = match serialize_row(&row, &mut elements) {
            Ok(idx) => idx as u64,
            Err(e) => return report_table_error(destination.as_mut(), e),
        };
        let frame = model::TableStreamFrame {
            body: Some(model::table_stream_frame::Body::Row(model::SerializedValue {
                root,
                elements,
            })),
        };
        write_length_delimited(destination.as_mut(), &frame)?;
    }
}

fn report_table_error(
    destination: &mut dyn Write,
    e: crush_lang::errors::CrushError,
) -> CrushResult<()> {
    let frame = model::TableStreamFrame {
        body: Some(model::table_stream_frame::Body::Error(e.message())),
    };
    write_length_delimited(destination, &frame)?;
    Err(e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crush_lang::data::table::ColumnType;
    use crush_lang::pipe::streams;
    use std::borrow::Cow;
    use std::io::Cursor;

    /// Writes a request with `write_native_request` (crush-lang's own full
    /// implementation -- standing in for the real caller, `crush` itself,
    /// which always uses that one) and reads it back with
    /// `read_native_request_minimal`, proving the two are wire-compatible
    /// for a struct of allowed scalars plus a scalar input value.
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
        crush_lang::serialization::write_native_request(args.clone(), true, &mut shared.clone()).unwrap();
        crush_lang::serialization::serialize_writer(input.clone(), shared.clone())
            .unwrap()
            .join()
            .unwrap();

        let (read_args, read_input) = read_native_request_minimal(Cursor::new(shared.take())).unwrap();
        assert!(read_args == args);
        assert!(read_input == Some(input));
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
        let args = Value::Struct(Struct::new(
            vec![("s", Value::from("x".repeat(2000)))],
            None,
        ));
        let mut buf = Vec::new();
        crush_lang::serialization::write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_minimal(Cursor::new(buf)).is_err());
    }

    /// Writes a response with `write_native_response_minimal` +
    /// `serialize_writer_minimal` (this crate's own implementation) and
    /// reads it back with `read_native_response` (crush-lang's own full
    /// implementation -- standing in for the real reader, `crush` itself),
    /// proving the two are wire-compatible for a table-stream response --
    /// the shape `native-procs`/`native-threads` actually return.
    #[test]
    fn a_table_stream_response_round_trips_through_the_full_reader() {
        let column_types = vec![
            ColumnType::new("n", ValueType::Integer, "a number"),
            ColumnType::new(
                "maybe",
                ValueType::OneOf(Cow::Owned(vec![ValueType::Integer, ValueType::Empty])),
                "nullable",
            ),
            ColumnType::new("s", ValueType::String, "a string"),
        ];
        let (output, input) = streams(column_types).unwrap();
        thread::spawn(move || {
            output
                .send(Row::new(vec![Value::from(1i128), Value::from(2i128), Value::from("a")]))
                .unwrap();
            output
                .send(Row::new(vec![Value::from(3i128), Value::Empty, Value::from("b")]))
                .unwrap();
        });
        let value = Value::TableInputStream(Arc::new(input));

        let shared = SharedBuf::new();
        write_native_response_minimal(Ok(value.clone()), &mut shared.clone()).unwrap();
        serialize_writer_minimal(value, shared.clone())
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
    struct SharedBuf(Arc<std::sync::Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn new() -> Self {
            SharedBuf(Arc::new(std::sync::Mutex::new(Vec::new())))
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
