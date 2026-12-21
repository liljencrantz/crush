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
//! `Scope`, a `Struct` with a `class` link, `Command`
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
//! defines its own `RestrictedValue` (see `value.rs`) with only the variants
//! the restricted allowlist already permits, and never names
//! `crush_lang::value::Value` anywhere in its own production code at all
//! -- only in its own tests, which construct real `Value`s purely to prove
//! wire compatibility with crush-lang's own full implementation (see
//! "Wire compatibility" below), never as part of what actually ships.
//!
//! `RestrictedValue` (see `value.rs`) deliberately omits `regex` from that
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
//! # No real (non-test) dependency on `crush-lang` at all
//!
//! This crate has its own `errors` module (`RestrictedError`/`RestrictedResult`),
//! not `crush_lang::errors::CrushError` -- that type is itself one big
//! enum with ~35 variants wrapping `crossbeam`/`regex`/`num_format`/
//! `chrono`/`nix`/`serde_json`/`markdown`/`prost` error types, the exact
//! same "one enum, so naming it at all pulls in glue for every variant"
//! problem `RestrictedValue` exists to avoid for `Value` -- using `CrushError`
//! here would reintroduce that same problem one level up. See `errors.rs`
//! for the real rationale.
//!
//! The only place this crate still names `crush_lang` at all is its own
//! tests (`tests/wire_compatibility.rs`, a dev-dependency only) -- see
//! "Wire compatibility" below for why those still need the real `Value`.
//! `native-procs`/`native-threads` separately depend on `crush-lang` in
//! their own right, for `native_hardening` (privilege-dropping); that's
//! unrelated to this crate.
//!
//! # Wire compatibility
//!
//! This crate's own `model` module is `prost`-generated from the exact same
//! `crush-lang/src/crush.proto` schema crush-lang's own build compiles (see
//! this crate's `build.rs`) -- two independent sets of generated Rust
//! bindings, but byte-identical on the wire, since protobuf's wire format
//! is a function of the schema's field numbers and types, not of which
//! generated struct happens to be encoding or decoding a given message. A
//! `RestrictedValue` this crate serializes is byte-for-byte something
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
//!   response (`value::RestrictedTableInput`): a `TableStreamHeader` naming its
//!   columns, then one `TableStreamFrame` per row as they arrive from the
//!   command's own producer thread. ("Output[s] a table stream" is this
//!   crate's own reading of that requirement: there is no wire-level
//!   distinction between `TableInputStream`/`TableOutputStream` in this
//!   protocol at all -- `StreamHeader.kind`'s `table` arm just means "a
//!   sequence of row frames follows", and the reading side, `crush` itself,
//!   always reconstructs the result as a `TableInputStream` -- something it
//!   can read from -- regardless of which one the producing side nominally
//!   had.)

pub mod errors;
/// Lossless bytes <-> string conversion, shared with crush itself (see the
/// `pua-escape` crate): re-exported so `#[restricted_signature]`'s generated code, and
/// any native command, can reach it through this crate.
pub use pua_escape;
pub mod hardening;
pub mod user_map;
pub mod value;

use errors::{RestrictedResult, data_error, error};
use model::{Element, element};
use prost::Message;
use std::io::{Read, Write};
use std::thread;
use value::{
    RestrictedColumnFormat, RestrictedColumnType, RestrictedLogLevel, RestrictedRow, RestrictedStreamMessage, RestrictedTableInput,
    RestrictedValue, RestrictedValueType,
};

pub mod model {
    include!(concat!(env!("OUT_DIR"), "/model.rs"));
}

/// Looks up `name` in a native command's own already-bound wire
/// arguments -- the one piece of lookup logic every native command's own
/// `parse()` needs, whether hand-written (as `native-procs`'s own
/// `find_arg` was) or generated by `#[restricted_signature(...)]` (the
/// `signature` crate's own, native-command-flavored macro -- see that
/// macro's own doc comment for why it calls this by name rather than
/// generating an equivalent lookup inline for every field).
pub fn find_restricted_argument<'a>(args: &'a [(String, RestrictedValue)], name: &str) -> Option<&'a RestrictedValue> {
    args.iter().find(|(n, _)| n == name).map(|(_, v)| v)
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

fn write_length_delimited(dest: &mut dyn Write, msg: &impl Message) -> RestrictedResult<()> {
    Ok(dest.write_all(&msg.encode_length_delimited_to_vec())?)
}

/// The combined byte budget `read_restricted_request_minimal` enforces across
/// the entire read -- the same value, and the same reasoning, as
/// `crush-lang::serialization::RESTRICTED_REQUEST_BYTE_CAP`.
const MINIMAL_REQUEST_BYTE_CAP: usize = 1024;

fn read_length_delimited<M: Message + Default>(
    src: &mut dyn Read,
    max_len: Option<usize>,
) -> RestrictedResult<Option<M>> {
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
        let payload = (first_byte[0] & 0x7f) as u64;
        // A u64 varint is at most 10 bytes, and the 10th (shift 63) carries only
        // bit 63. Reject anything longer or wider explicitly, rather than letting
        // the shift panic (debug) or silently drop high bits (release).
        if shift == 63 && payload > 1 {
            return data_error("Corrupt native-wire (minimal) stream: frame length varint overflows 64 bits");
        }
        len |= payload << shift;
        if first_byte[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 63 {
            return data_error("Corrupt native-wire (minimal) stream: frame length varint longer than 10 bytes");
        }
    }
    if let Some(max) = max_len {
        if len > max as u64 {
            return data_error(format!(
                "native-wire (minimal) frame length {} exceeds the {}-byte restricted-deserialization limit",
                len, max
            ));
        }
    }
    // `take`+`read_to_end`, not `vec![0; len]`+`read_exact`: the buffer only
    // grows as bytes actually arrive, so a lying length prefix (with no
    // `max_len`) costs at most what the peer really sends instead of an
    // up-front allocation of `len` bytes that aborts the process.
    let mut buf = Vec::new();
    (&mut *src).take(len).read_to_end(&mut buf)?;
    if (buf.len() as u64) < len {
        return data_error("Truncated native-wire (minimal) stream: frame shorter than its length prefix");
    }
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

// --- pup protocol negotiation (responder side) ------------------------------
//
// An independent copy of crush-lang's own live-handshake primitives
// (`crush-lang/src/serialization/mod.rs`'s `negotiate_as_responder`/
// `pick_shared_version`), specialized for this crate's own "degenerate
// single-version responder" design: unlike crush-lang's own
// `PUP_SUPPORTED_LIVE_VERSIONS`, which can name more than one supported
// range at once, a native command built on this crate is always rebuilt and
// reinstalled in lockstep with whatever `crush` binary ships alongside it,
// so there's never a reason for one to lag behind supporting an older
// version the other has already dropped -- there is exactly one version to
// check for membership, never several to pick the highest of.

/// The one pup protocol version this crate's own responder side ever
/// supports. Not a range (contrast crush-lang's own
/// `PUP_SUPPORTED_LIVE_VERSIONS`) -- see this module's own "pup protocol
/// negotiation" doc comment above for why a single constant is the right
/// shape here.
pub const RESTRICTED_PUP_VERSION: u32 = 2;

/// Runs this crate's own responder side of the live pup version handshake:
/// the counterpart to `crush_lang::serialization::negotiate_as_initiator`,
/// run by `crush` itself (the parent of a native command process) just
/// before writing a request. Reads the initiator's `ProtocolSupported`
/// frame off `source`, checks whether `RESTRICTED_PUP_VERSION` falls within
/// one of the offered `(start_inclusive, end_exclusive)` ranges, then writes
/// a `ProtocolNegotiationResult` back to `destination` naming either
/// `RESTRICTED_PUP_VERSION` (`selected_version`) or a refusal -- the exact
/// same two message shapes crush-lang's own `write_protocol_supported`/
/// `read_protocol_selected` speak, field-number-for-field-number (see this
/// crate's own `crush_restricted.proto`), so either side of this exchange
/// can be read by the other implementation's reader.
///
/// On acceptance, then reads the `FormatHeader` the initiator writes next and
/// refuses anything but `NONE` (see `reject_restricted_format_header_compression`).
///
/// Returns `RESTRICTED_PUP_VERSION` on success. On a frame missing, malformed,
/// or naming no versions at all, or on a frame whose ranges don't cover
/// `RESTRICTED_PUP_VERSION`, returns a clean `RestrictedError` -- never a
/// panic -- after still writing (and flushing) the refusal reply in the
/// latter case, so the initiator's own blocking read of that reply doesn't
/// hang waiting for a response that will never come.
pub fn negotiate_restricted_protocol_version(
    source: &mut dyn Read,
    destination: &mut dyn Write,
) -> RestrictedResult<u32> {
    let Some(offered) = read_length_delimited::<model::ProtocolSupported>(source, None)? else {
        return data_error("Bad pup handshake: missing ProtocolSupported frame");
    };
    if offered.versions.is_empty() {
        return data_error("Bad pup handshake: ProtocolSupported names no versions");
    }

    let covered = offered.versions.iter().any(|range| {
        range.start_inclusive <= RESTRICTED_PUP_VERSION && RESTRICTED_PUP_VERSION < range.end_exclusive
    });

    if covered {
        let response = model::ProtocolNegotiationResult {
            result: Some(model::protocol_negotiation_result::Result::SelectedVersion(
                RESTRICTED_PUP_VERSION,
            )),
        };
        write_length_delimited(destination, &response)?;
        destination.flush()?;
        // The initiator follows an accepted handshake with the agreed version's
        // `FormatHeader` (always `NONE` for a live exchange -- see crush-lang's
        // `negotiate_as_initiator`), read and checked here before the caller
        // goes on to read the real request.
        reject_restricted_format_header_compression(source)?;
        Ok(RESTRICTED_PUP_VERSION)
    } else {
        let response = model::ProtocolNegotiationResult {
            result: Some(model::protocol_negotiation_result::Result::Refused(
                model::protocol_negotiation_result::Refused {},
            )),
        };
        write_length_delimited(destination, &response)?;
        destination.flush()?;
        data_error(format!(
            "Bad pup handshake: no shared protocol version (this crate only supports version {})",
            RESTRICTED_PUP_VERSION
        ))
    }
}

/// Reads one `FormatHeader` message off `source` and confirms its
/// `compression` is `NONE`, refusing cleanly on anything else -- never
/// decoding a non-`NONE` payload, since this crate has no real (non-dev)
/// dependency on a decompression library at all (see this crate's own
/// `Cargo.toml`). Called by `negotiate_restricted_protocol_version` right
/// after it accepts a handshake: the initiator (crush-lang's
/// `negotiate_as_initiator`) always follows an accepted handshake with one
/// `FormatHeader`, naming `NONE` -- a live exchange is never compressed, so
/// anything else can only be a corrupt or hostile stream, refused here
/// before a single byte of the request is read, exactly as the design's
/// "crush-restricted-lang never gains a real dependency on a decompression
/// library" constraint requires.
pub fn reject_restricted_format_header_compression(source: &mut dyn Read) -> RestrictedResult<()> {
    let Some(header) = read_length_delimited::<model::FormatHeader>(source, None)? else {
        return data_error("Bad pup handshake: missing FormatHeader frame");
    };
    if header.compression != model::format_header::Compression::None as i32 {
        return data_error(format!(
            "Bad pup handshake: crush-restricted-lang never decompresses (compression id {})",
            header.compression
        ));
    }
    Ok(())
}

// --- scalar value codec ----------------------------------------------------
//
// Each of these has exactly one match arm per `RestrictedValue` variant, by
// construction -- there is no "default"/fallback arm, and (unlike
// crush-lang's own `Value`) there is no *other* variant for one to even
// fall back from: `RestrictedValue` only has the allowlist's own members.

fn push_element(elements: &mut Vec<Element>, el: element::Element) -> usize {
    let idx = elements.len();
    elements.push(Element { element: Some(el) });
    idx
}

/// Writes a single `RestrictedValue` as one `Element`, returning its index.
fn serialize_scalar_element(value: &RestrictedValue, elements: &mut Vec<Element>) -> RestrictedResult<usize> {
    let el = match value {
        RestrictedValue::String(s) => element::Element::String(s.clone()),
        RestrictedValue::Glob(s) => element::Element::Glob(s.clone()),
        RestrictedValue::File(f) => {
            use std::os::unix::ffi::OsStrExt;
            element::Element::File(f.as_os_str().as_bytes().to_vec())
        }
        RestrictedValue::Binary(b) => element::Element::Binary(b.clone()),
        RestrictedValue::Float(f) => element::Element::Float(*f),
        RestrictedValue::Bool(b) => element::Element::Bool(*b),
        RestrictedValue::Empty => element::Element::Empty(false),
        RestrictedValue::Time(t) => element::Element::Time(
            t.timestamp_nanos_opt()
                .ok_or("native-wire (minimal): time value out of range")?,
        ),
        RestrictedValue::Integer(i) => {
            return Ok(push_element(
                elements,
                match i64::try_from(*i) {
                    Ok(v) => element::Element::SmallInteger(v),
                    Err(_) => element::Element::LargeInteger(i.to_string()),
                },
            ));
        }
        RestrictedValue::Duration(d) => {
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

/// Reads a single `Element` back into a `RestrictedValue`, accepting exactly
/// the allowlist `serialize_scalar_element` writes. Anything else (a
/// `Dict`, `List`, `Struct`, `Closure`, `Scope`, a `Regex`, a nested
/// `Table`/`Row`/`ColumnType`, ...) has no match arm here at all and falls
/// through to the final `_ =>` rejection -- `Regex` is deliberately not
/// one of `RestrictedValue`'s own variants at all, see that type's own doc
/// comment for why.
fn deserialize_scalar_value(idx: usize, elements: &[Element]) -> RestrictedResult<RestrictedValue> {
    let Some(el) = elements.get(idx).and_then(|e| e.element.as_ref()) else {
        return data_error("native-wire (minimal): missing element");
    };
    match el {
        element::Element::String(s) => Ok(RestrictedValue::String(s.clone())),
        element::Element::Glob(v) => Ok(RestrictedValue::Glob(v.clone())),
        element::Element::File(f) => {
            use std::os::unix::ffi::OsStringExt;
            Ok(RestrictedValue::File(std::path::PathBuf::from(
                std::ffi::OsString::from_vec(f.clone()),
            )))
        }
        element::Element::Binary(b) => Ok(RestrictedValue::Binary(b.clone())),
        element::Element::Float(v) => Ok(RestrictedValue::Float(*v)),
        element::Element::Bool(v) => Ok(RestrictedValue::Bool(*v)),
        element::Element::Empty(_) => Ok(RestrictedValue::Empty),
        element::Element::Time(t) => {
            use chrono::TimeZone;
            Ok(RestrictedValue::Time(chrono::Local.timestamp_nanos(*t)))
        }
        element::Element::SmallInteger(v) => Ok(RestrictedValue::Integer(*v as i128)),
        element::Element::LargeInteger(s) => Ok(RestrictedValue::Integer(s.parse()?)),
        // `try_seconds`/`checked_add`, not `seconds`/`+`: both of those panic (in
        // release builds too) on a `secs`/`nanos` pair outside `chrono::Duration`'s
        // range, and both fields here come straight off the wire.
        element::Element::Duration(d) => chrono::Duration::try_seconds(d.secs)
            .and_then(|s| s.checked_add(&chrono::Duration::nanoseconds(d.nanos as i64)))
            .map(RestrictedValue::Duration)
            .ok_or_else(|| {
                data_error::<()>("native-wire (minimal): duration value out of range").unwrap_err()
            }),
        _ => data_error(
            "native-wire (minimal) restricted deserialization: disallowed element kind \
             (not one of integer/float/bool/duration/time/string/file/glob/binary)",
        ),
    }
}

// --- RestrictedValueType / RestrictedColumnType / RestrictedRow codec (write side only) -
//
// Needed only for a table-stream *response* (native-procs/native-threads's
// own case): a `TableStreamHeader` names its columns via `ColumnType`
// elements, each of which names its own cell type via a `Type` element.
// Read-side support for any of these three is deliberately not implemented
// -- a setuid-restricted command never receives a table as an argument or
// input value, only ever sends one as its own result.

/// Writes a `RestrictedValueType`'s own wire encoding -- the restricted
/// allowlist's own kinds plus `OneOf` (exactly what a real column -- e.g.
/// threads' own nullable `pid` column, `OneOf([Integer, Empty])` --
/// actually needs).
fn serialize_value_type(value_type: &RestrictedValueType, elements: &mut Vec<Element>) -> RestrictedResult<usize> {
    use model::r#type::SimpleTypeKind;
    use model::r#type::Type::SimpleType;

    if let RestrictedValueType::OneOf(types) = value_type {
        let one_of = model::OneOf {
            types: types
                .iter()
                .map(|t| serialize_value_type(t, elements).map(|idx| idx as u64))
                .collect::<RestrictedResult<Vec<_>>>()?,
        };
        return Ok(push_element(
            elements,
            element::Element::Type(model::Type {
                r#type: Some(model::r#type::Type::OneOf(one_of)),
            }),
        ));
    }

    let simple = match value_type {
        RestrictedValueType::String => SimpleTypeKind::String,
        RestrictedValueType::Integer => SimpleTypeKind::Integer,
        RestrictedValueType::Float => SimpleTypeKind::Float,
        RestrictedValueType::Bool => SimpleTypeKind::Bool,
        RestrictedValueType::Duration => SimpleTypeKind::Duration,
        RestrictedValueType::Time => SimpleTypeKind::Time,
        RestrictedValueType::File => SimpleTypeKind::File,
        RestrictedValueType::Glob => SimpleTypeKind::Glob,
        RestrictedValueType::Binary => SimpleTypeKind::Binary,
        RestrictedValueType::Empty => SimpleTypeKind::Empty,
        RestrictedValueType::OneOf(_) => unreachable!("handled above"),
    };
    Ok(push_element(
        elements,
        element::Element::Type(model::Type {
            r#type: Some(SimpleType(simple as i32)),
        }),
    ))
}

fn column_format_to_i32(format: RestrictedColumnFormat) -> i32 {
    match format {
        RestrictedColumnFormat::None => 0,
        RestrictedColumnFormat::Percentage => 1,
        RestrictedColumnFormat::Temperature => 2,
        RestrictedColumnFormat::ByteUnit => 3,
    }
}

fn serialize_column_type(column_type: &RestrictedColumnType, elements: &mut Vec<Element>) -> RestrictedResult<usize> {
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

fn serialize_row(row: &RestrictedRow, elements: &mut Vec<Element>) -> RestrictedResult<usize> {
    let mut cells = Vec::with_capacity(row.len());
    for cell in row {
        cells.push(serialize_scalar_element(cell, elements)? as u64);
    }
    Ok(push_element(elements, element::Element::Row(model::Row { cells })))
}

// --- flat named-arguments codec (read side only) ----------------------------
//
// The arguments `read_restricted_request_minimal` always expects: a flat list
// of (name, scalar value) pairs -- deliberately with no `class`-link
// concept at all (the wire-constructible class-link bypass crush-lang's
// own `check_restricted_arguments` guards against post hoc, see that
// function's own doc comment, simply has nothing to bypass here: this
// crate's own type system has no struct-with-class in the first place).
fn deserialize_named_arguments(idx: usize, elements: &[Element]) -> RestrictedResult<Vec<(String, RestrictedValue)>> {
    let Some(element::Element::Struct(s)) = elements.get(idx).and_then(|e| e.element.as_ref()) else {
        return data_error("native-wire (minimal): arguments value must be a struct");
    };
    if !matches!(s.class, None | Some(model::r#struct::Class::HasClass(false))) {
        return data_error("native-wire (minimal): arguments struct must not have a class");
    }
    if !matches!(s.kind, None | Some(model::r#struct::Kind::Data(_))) {
        return data_error("native-wire (minimal): arguments struct must be plain data");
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

/// Reads a native command's own request off `source`: a `RestrictedCommandRequest`
/// header, a flat scalar-only named-arguments list, and -- if `has_input`
/// said so -- a single scalar `input` value. Enforces the exact same
/// restricted allowlist and combined byte cap as `crush-lang`'s own
/// `read_native_request_restricted`, structurally: every value this reads
/// goes through `deserialize_scalar_value`/`deserialize_named_arguments`,
/// neither of which has a match arm for anything beyond the allowlist, so
/// there's no separate post-hoc check to remember to run.
pub fn read_restricted_request_minimal(
    source: impl Read,
) -> RestrictedResult<(Vec<(String, RestrictedValue)>, Option<RestrictedValue>)> {
    let mut capped = ByteCappedReader::new(source, MINIMAL_REQUEST_BYTE_CAP);
    let max_len = Some(MINIMAL_REQUEST_BYTE_CAP);

    let Some(request) =
        read_length_delimited::<model::RestrictedCommandRequest>(&mut capped, max_len)?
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

/// Writes a native command's own response header: first, one
/// `RestrictedCommandResponse{log: ...}` frame per entry in `logs`, in order;
/// then, on `Ok`, a `RestrictedCommandResponse{outcome: Ok(true)}` frame and
/// nothing else -- the caller still owes the real result value, via
/// `serialize_writer_minimal`, afterward; on `Err`, a
/// `RestrictedCommandResponse{error: Error{code, message}}` frame and nothing
/// further.
pub fn write_restricted_response_minimal(
    logs: &[model::Log],
    result: RestrictedResult<()>,
    destination: &mut dyn Write,
) -> RestrictedResult<()> {
    for log in logs {
        let response = model::RestrictedCommandResponse {
            outcome: Some(model::restricted_command_response::Outcome::Log(log.clone())),
        };
        write_length_delimited(destination, &response)?;
    }
    match result {
        Ok(()) => {
            let response = model::RestrictedCommandResponse {
                outcome: Some(model::restricted_command_response::Outcome::Ok(true)),
            };
            write_length_delimited(destination, &response)
        }
        Err(e) => {
            let response = model::RestrictedCommandResponse {
                outcome: Some(model::restricted_command_response::Outcome::Error(model::Error {
                    code: e.code().to_string(),
                    message: e.message(),
                })),
            };
            write_length_delimited(destination, &response)
        }
    }
}

/// A handle for `serialize_writer_minimal`'s own background write (only for
/// `RestrictedOutcome::Table` -- see that function's own doc comment). `join` is
/// a no-op for every other value, since nothing was spawned.
pub struct CompletionHandle(Option<thread::JoinHandle<RestrictedResult<()>>>);

impl CompletionHandle {
    fn done() -> Self {
        CompletionHandle(None)
    }

    fn spawned(handle: thread::JoinHandle<RestrictedResult<()>>) -> Self {
        CompletionHandle(Some(handle))
    }

    pub fn join(self) -> RestrictedResult<()> {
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
/// scalar value, kept as its own enum rather than reusing `RestrictedValue`
/// (which has no "this is actually a table stream" variant at all, by
/// design -- see `value.rs`'s own doc comment).
pub enum RestrictedOutcome {
    Table(RestrictedTableInput),
    Scalar(RestrictedValue),
}

/// Writes `result` to `destination`. For `RestrictedOutcome::Table` -- the one
/// shape `native-procs`/`native-threads` actually return -- writing
/// happens on a newly spawned thread, exactly like
/// `crush-lang::serialization::serialize_writer`'s own handling of a
/// `Value::TableInputStream`: a `StreamHeader{table: ...}` frame naming the
/// columns, then one `TableStreamFrame` per row as it actually arrives
/// from the stream's own producer. For `RestrictedOutcome::Scalar`, this writes
/// a single `StreamHeader{value: true}` frame followed by one
/// `TableStreamFrame{row: SerializedValue{...}}` frame -- the exact same
/// message type real table rows use, treating the atomic value as "a
/// one-row response" rather than inventing a separate wrapper message --
/// synchronously, and returns an already-`done` handle.
pub fn serialize_writer_minimal(
    result: RestrictedOutcome,
    destination: impl Write + Send + 'static,
) -> RestrictedResult<CompletionHandle> {
    match result {
        RestrictedOutcome::Table(stream) => {
            let handle = thread::Builder::new()
                .name("native-wire-minimal-stream-writer".to_string())
                .spawn(move || write_table_stream(stream, Box::new(destination)))?;
            Ok(CompletionHandle::spawned(handle))
        }
        RestrictedOutcome::Scalar(value) => {
            let mut destination = destination;
            let header = model::StreamHeader {
                kind: Some(model::stream_header::Kind::Value(true)),
            };
            write_length_delimited(&mut destination, &header)?;
            let mut elements = Vec::new();
            let root = serialize_scalar_element(&value, &mut elements)? as u64;
            let frame = model::TableStreamFrame {
                body: Some(model::table_stream_frame::Body::Row(model::SerializedValue { root, elements })),
            };
            write_length_delimited(&mut destination, &frame)?;
            Ok(CompletionHandle::done())
        }
    }
}

/// Mirrors `RestrictedLogLevel`'s three variants onto the wire's own
/// `model::LogLevel`, 1:1 -- see `RestrictedLogLevel`'s own doc comment in
/// `value.rs` for why this crate keeps its own, independent enum instead of
/// reusing `crush_lang::errors::LogLevel`.
fn restricted_log_level_to_model(level: RestrictedLogLevel) -> model::LogLevel {
    match level {
        RestrictedLogLevel::Debug => model::LogLevel::Debug,
        RestrictedLogLevel::Info => model::LogLevel::Info,
        RestrictedLogLevel::Warning => model::LogLevel::Warning,
    }
}

/// `stream.recv()`'s `Err(())` is always a clean end of stream (the sender
/// half dropped) -- see `RestrictedTableInput::recv`'s own doc comment for why
/// this crate's own producer/consumer pair has no separate "a real error
/// occurred mid-stream" signal distinct from an explicit `RestrictedStreamMessage::
/// Error(...)` sent deliberately through the channel: a panicking producer
/// thread (as opposed to one that cleanly reports its own failure) is caught
/// by `run()`'s own `JoinHandle::join()` check instead (see
/// `native-procs`/`native-threads`'s own `run()`).
fn write_table_stream(stream: RestrictedTableInput, mut destination: Box<dyn Write + Send>) -> RestrictedResult<()> {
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
        let message = match stream.recv() {
            Ok(message) => message,
            Err(()) => return Ok(()),
        };
        match message {
            RestrictedStreamMessage::Row(row) => {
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
            RestrictedStreamMessage::Log { message, level } => {
                let frame = model::TableStreamFrame {
                    body: Some(model::table_stream_frame::Body::Log(model::Log {
                        message,
                        level: restricted_log_level_to_model(level) as i32,
                    })),
                };
                write_length_delimited(destination.as_mut(), &frame)?;
            }
            RestrictedStreamMessage::Error(e) => {
                let frame = model::TableStreamFrame {
                    body: Some(model::table_stream_frame::Body::Error(model::Error {
                        code: e.code().to_string(),
                        message: e.message(),
                    })),
                };
                write_length_delimited(destination.as_mut(), &frame)?;
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use errors::RestrictedError;
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};
    use value::restricted_table_stream;

    /// `write_table_stream` takes ownership of its `Box<dyn Write + Send>`
    /// destination (which must be `'static`, ruling out `&mut Vec<u8>`
    /// borrowed from the test's own stack frame) and never hands it back --
    /// this shares the underlying buffer instead, so the test can read what
    /// was written after the call returns.
    #[derive(Clone)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().write(buf)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.0.lock().unwrap().flush()
        }
    }

    #[test]
    fn write_table_stream_writes_row_then_log_then_error_frames() {
        let (output, input) = restricted_table_stream(vec![]);
        output.send(vec![]).unwrap();
        output.send_log("careful", RestrictedLogLevel::Info).unwrap();
        output.send_error(RestrictedError::InvalidData("boom".into())).unwrap();
        drop(output);

        let shared = SharedBuf(Arc::new(Mutex::new(Vec::new())));
        write_table_stream(input, Box::new(shared.clone())).unwrap();
        let buf = shared.0.lock().unwrap().clone();

        let mut cursor = Cursor::new(buf);
        let header: model::StreamHeader = read_length_delimited(&mut cursor, None).unwrap().unwrap();
        assert!(matches!(header.kind, Some(model::stream_header::Kind::Table(_))));

        let frame1: model::TableStreamFrame = read_length_delimited(&mut cursor, None).unwrap().unwrap();
        assert!(matches!(frame1.body, Some(model::table_stream_frame::Body::Row(_))));

        let frame2: model::TableStreamFrame = read_length_delimited(&mut cursor, None).unwrap().unwrap();
        match frame2.body {
            Some(model::table_stream_frame::Body::Log(log)) => {
                assert_eq!(log.message, "careful");
                assert_eq!(log.level, model::LogLevel::Info as i32);
            }
            _ => panic!("expected Log frame"),
        }

        let frame3: model::TableStreamFrame = read_length_delimited(&mut cursor, None).unwrap().unwrap();
        match frame3.body {
            Some(model::table_stream_frame::Body::Error(error)) => {
                assert_eq!(error.code, "InvalidData");
                assert_eq!(error.message, "boom");
            }
            _ => panic!("expected Error frame"),
        }

        // Stream ends right after the Error frame -- no further frame written.
        let trailing: Option<model::TableStreamFrame> = read_length_delimited(&mut cursor, None).unwrap();
        assert!(trailing.is_none());
    }

    #[test]
    fn write_restricted_response_minimal_flushes_logs_before_the_outcome() {
        let logs = vec![model::Log { message: "careful".into(), level: model::LogLevel::Info as i32 }];
        let mut buf = Vec::new();
        write_restricted_response_minimal(&logs, Ok(()), &mut buf).unwrap();

        let mut cursor = Cursor::new(buf);
        let frame1: model::RestrictedCommandResponse = read_length_delimited(&mut cursor, None).unwrap().unwrap();
        match frame1.outcome {
            Some(model::restricted_command_response::Outcome::Log(log)) => {
                assert_eq!(log.message, "careful");
                assert_eq!(log.level, model::LogLevel::Info as i32);
            }
            _ => panic!("expected Log frame"),
        }

        let frame2: model::RestrictedCommandResponse = read_length_delimited(&mut cursor, None).unwrap().unwrap();
        assert!(matches!(frame2.outcome, Some(model::restricted_command_response::Outcome::Ok(true))));

        let trailing: Option<model::RestrictedCommandResponse> = read_length_delimited(&mut cursor, None).unwrap();
        assert!(trailing.is_none());
    }

    fn duration_element(secs: i64, nanos: i32) -> Vec<Element> {
        vec![Element { element: Some(element::Element::Duration(model::Duration { secs, nanos })) }]
    }

    /// `secs` far beyond what `chrono::Duration` can represent used to panic
    /// inside `chrono::Duration::seconds` (in release builds too) rather than
    /// being rejected as corrupt input.
    #[test]
    fn duration_with_out_of_range_secs_is_a_clean_error() {
        for secs in [i64::MAX, i64::MIN, i64::MAX / 1000 + 1, i64::MIN / 1000 - 1] {
            let res = deserialize_scalar_value(0, &duration_element(secs, 0));
            assert!(res.is_err(), "secs={} should be rejected", secs);
        }
    }

    /// In-range `secs` plus a `nanos` that pushes the sum just past
    /// `chrono::Duration::MAX`/`MIN` used to panic inside `Duration + Duration`.
    #[test]
    fn duration_whose_nanos_push_it_out_of_range_is_a_clean_error() {
        let max_secs = chrono::Duration::MAX.num_seconds();
        assert!(deserialize_scalar_value(0, &duration_element(max_secs, i32::MAX)).is_err());
        let min_secs = chrono::Duration::MIN.num_seconds();
        assert!(deserialize_scalar_value(0, &duration_element(min_secs, i32::MIN)).is_err());
    }

    #[test]
    fn in_range_durations_still_round_trip() {
        for d in [
            chrono::Duration::seconds(3),
            chrono::Duration::nanoseconds(-1_500_000_001),
            chrono::Duration::MAX,
            chrono::Duration::MIN,
        ] {
            let mut elements = Vec::new();
            let idx = serialize_scalar_element(&RestrictedValue::Duration(d), &mut elements).unwrap();
            match deserialize_scalar_value(idx, &elements).unwrap() {
                RestrictedValue::Duration(back) => assert_eq!(back, d),
                _ => panic!("expected a duration"),
            }
        }
    }

    /// A frame-length varint with more continuation bytes than any 64-bit
    /// value needs used to panic with "attempt to shift left with overflow"
    /// in debug builds (and silently wrap in release).
    #[test]
    fn overlong_frame_length_varint_is_a_clean_error() {
        let mut bytes = vec![0x80u8; 11];
        bytes.push(0x00);
        let res: RestrictedResult<Option<model::StreamHeader>> =
            read_length_delimited(&mut Cursor::new(bytes), None);
        assert!(res.is_err());
    }

    /// The tenth byte of a varint holds only bit 63; anything more would be
    /// silently discarded by the shift, so it must be rejected too.
    #[test]
    fn frame_length_varint_overflowing_64_bits_is_a_clean_error() {
        let mut bytes = vec![0xffu8; 9];
        bytes.push(0x02);
        let res: RestrictedResult<Option<model::StreamHeader>> =
            read_length_delimited(&mut Cursor::new(bytes), None);
        assert!(res.is_err());
    }

    /// With no `max_len`, a length prefix claiming far more bytes than follow
    /// used to be allocated up front (aborting the process); it must now just
    /// report a truncated frame.
    #[test]
    fn huge_unbounded_length_prefix_without_payload_is_a_clean_error() {
        let mut bytes = vec![0xffu8; 9];
        bytes.push(0x01);
        let res: RestrictedResult<Option<model::StreamHeader>> =
            read_length_delimited(&mut Cursor::new(bytes), None);
        assert!(res.is_err());
    }

    /// The same overlong varint, through the public entry point a setuid
    /// native command actually calls on its (attacker-controlled) stdin.
    #[test]
    fn overlong_varint_through_read_restricted_request_minimal_is_a_clean_error() {
        let bytes = vec![0x80u8; 64];
        assert!(read_restricted_request_minimal(Cursor::new(bytes)).is_err());
    }

    #[test]
    fn maximal_ten_byte_varint_is_still_accepted_by_the_varint_decoder() {
        // u64::MAX encoded as a varint: nine 0xff bytes then 0x01. Rejected only
        // by the explicit max_len check, never by the varint decoding itself.
        let mut bytes = vec![0xffu8; 9];
        bytes.push(0x01);
        let res: RestrictedResult<Option<model::StreamHeader>> =
            read_length_delimited(&mut Cursor::new(bytes), Some(10));
        let msg = res.unwrap_err().message();
        assert!(msg.contains(&u64::MAX.to_string()), "unexpected error: {}", msg);
    }

    #[test]
    fn scalar_outcome_is_written_as_a_table_stream_frame_sequence() {
        let shared = SharedBuf(Arc::new(Mutex::new(Vec::new())));
        serialize_writer_minimal(RestrictedOutcome::Scalar(RestrictedValue::Integer(1)), shared.clone())
            .unwrap().join().unwrap();
        let buf = shared.0.lock().unwrap().clone();

        let mut cursor = Cursor::new(buf);
        let header: model::StreamHeader = read_length_delimited(&mut cursor, None).unwrap().unwrap();
        assert!(matches!(header.kind, Some(model::stream_header::Kind::Value(true))));

        let frame: model::TableStreamFrame = read_length_delimited(&mut cursor, None).unwrap().unwrap();
        match frame.body {
            Some(model::table_stream_frame::Body::Row(sv)) => {
                assert_eq!(sv.root, 0);
                assert_eq!(sv.elements.len(), 1);
                assert!(matches!(
                    sv.elements[0].element,
                    Some(model::element::Element::SmallInteger(1))
                ));
            }
            _ => panic!("expected Row frame"),
        }

        let trailing: Option<model::TableStreamFrame> = read_length_delimited(&mut cursor, None).unwrap();
        assert!(trailing.is_none());
    }

    #[test]
    fn negotiate_restricted_protocol_version_accepts_a_range_covering_its_own_version() {
        let offered = model::ProtocolSupported {
            versions: vec![model::protocol_supported::VersionRange {
                start_inclusive: 0,
                end_exclusive: RESTRICTED_PUP_VERSION + 1,
            }],
        };
        let mut request = Vec::new();
        write_length_delimited(&mut request, &offered).unwrap();
        write_length_delimited(
            &mut request,
            &model::FormatHeader { compression: model::format_header::Compression::None as i32 },
        )
        .unwrap();

        let mut reply = Vec::new();
        let version = negotiate_restricted_protocol_version(&mut Cursor::new(request), &mut reply).unwrap();
        assert_eq!(version, RESTRICTED_PUP_VERSION);

        let response: model::ProtocolNegotiationResult =
            read_length_delimited(&mut Cursor::new(reply), None).unwrap().unwrap();
        assert_eq!(
            response.result,
            Some(model::protocol_negotiation_result::Result::SelectedVersion(RESTRICTED_PUP_VERSION))
        );
    }

    /// A hand-built `ProtocolSupported` whose ranges don't cover
    /// `RESTRICTED_PUP_VERSION` must be refused cleanly -- a `RestrictedResult::Err`,
    /// not a panic -- and the refusal must still be written back, so the
    /// initiator's own blocking read of the reply never hangs waiting for a
    /// response that will never come.
    #[test]
    fn negotiate_restricted_protocol_version_refuses_a_protocol_supported_with_no_overlap() {
        let offered = model::ProtocolSupported {
            versions: vec![model::protocol_supported::VersionRange {
                start_inclusive: RESTRICTED_PUP_VERSION + 1,
                end_exclusive: RESTRICTED_PUP_VERSION + 5,
            }],
        };
        let mut request = Vec::new();
        write_length_delimited(&mut request, &offered).unwrap();

        let mut reply = Vec::new();
        let result = negotiate_restricted_protocol_version(&mut Cursor::new(request), &mut reply);
        assert!(result.is_err());

        let response: model::ProtocolNegotiationResult =
            read_length_delimited(&mut Cursor::new(reply), None).unwrap().unwrap();
        assert!(matches!(
            response.result,
            Some(model::protocol_negotiation_result::Result::Refused(_))
        ));
    }

    /// A hand-built request whose `FormatHeader.compression` is `ZSTD` must
    /// be refused cleanly, with no decompression code ever invoked --
    /// confirmable structurally, since no new dependency appears in
    /// `crush-restricted-lang/Cargo.toml`, and this test constructs the
    /// bytes by hand (via this crate's own generated `model::FormatHeader`)
    /// rather than through any real compressor.
    #[test]
    fn reject_restricted_format_header_compression_refuses_zstd_without_decompressing() {
        let header = model::FormatHeader {
            compression: model::format_header::Compression::Zstd as i32,
        };
        let mut bytes = Vec::new();
        write_length_delimited(&mut bytes, &header).unwrap();

        let result = reject_restricted_format_header_compression(&mut Cursor::new(bytes));
        assert!(result.is_err());
    }

    /// The `NONE` counterpart of the test above: the one `compression` id
    /// this crate's responder ever accepts.
    #[test]
    fn reject_restricted_format_header_compression_accepts_none() {
        let header = model::FormatHeader {
            compression: model::format_header::Compression::None as i32,
        };
        let mut bytes = Vec::new();
        write_length_delimited(&mut bytes, &header).unwrap();

        let result = reject_restricted_format_header_compression(&mut Cursor::new(bytes));
        assert!(result.is_ok());
    }

    /// The real production path: an accepted handshake followed by a
    /// `FormatHeader` naming `ZSTD` is refused by
    /// `negotiate_restricted_protocol_version` itself, before the caller
    /// would ever read the request.
    #[test]
    fn negotiate_restricted_protocol_version_refuses_a_compressed_live_exchange() {
        let mut request = Vec::new();
        write_length_delimited(
            &mut request,
            &model::ProtocolSupported {
                versions: vec![model::protocol_supported::VersionRange {
                    start_inclusive: 0,
                    end_exclusive: RESTRICTED_PUP_VERSION + 1,
                }],
            },
        )
        .unwrap();
        write_length_delimited(
            &mut request,
            &model::FormatHeader { compression: model::format_header::Compression::Zstd as i32 },
        )
        .unwrap();

        let mut reply = Vec::new();
        assert!(negotiate_restricted_protocol_version(&mut Cursor::new(request), &mut reply).is_err());
    }
}

