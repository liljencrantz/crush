use arcstr::ArcStr;
use crate::lang::any_str::AnyStr;
use crate::lang::data::binary::{BinaryReader, binary_channel};
use crate::lang::data::dict::Dict;
use crate::lang::data::list::List;
use crate::lang::data::r#struct::Struct;
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::{CrushResult, command_error, data_error, error};
use crate::lang::pipe::streams;
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};
use model::Element;
use model::SerializedValue;
use prost::Message;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::Arc;
use std::thread;

mod dict_serializer;
mod integer_serializer;
mod list_serializer;
mod scope_serializer;
mod string_serializer;
mod struct_serializer;
mod table_serializer;
mod tracked_string_serializer;
mod value_serializer;
mod value_type_serializer;

#[cfg(test)]
mod proto_roundtrip_tests;

pub mod model {
    include!(concat!(env!("OUT_DIR"), "/model.rs"));
}

pub struct SerializationState {
    pub with_id: HashMap<u64, usize>,
    pub values: HashMap<Value, usize>,
}

pub struct DeserializationState {
    pub env: Scope,
    pub values: HashMap<usize, Value>,
    pub lists: HashMap<usize, Arc<List>>,
    pub types: HashMap<usize, ValueType>,
    pub dicts: HashMap<usize, Arc<Dict>>,
    pub structs: HashMap<usize, Struct>,
    pub scopes: HashMap<usize, Scope>,
}

fn new_serialization_state() -> SerializationState {
    SerializationState {
        with_id: HashMap::new(),
        values: HashMap::new(),
    }
}

fn new_deserialization_state(env: &Scope) -> DeserializationState {
    DeserializationState {
        values: HashMap::new(),
        types: HashMap::new(),
        lists: HashMap::new(),
        dicts: HashMap::new(),
        structs: HashMap::new(),
        scopes: HashMap::new(),
        env: env.clone(),
    }
}

fn build_serialized_value(value: Value) -> CrushResult<SerializedValue> {
    let mut res = SerializedValue::default();
    let mut state = new_serialization_state();
    res.root = value.materialize()?.serialize(&mut res.elements, &mut state)? as u64;
    Ok(res)
}

/// Writes `msg` to `dest` with a protobuf-style varint length prefix --
/// `M::encode_length_delimited` already builds exactly this, this just adds
/// writing the result. The counterpart to `read_length_delimited` below: every
/// frame of the incremental pup wire format (see this module's own doc comment,
/// `StreamHeader`/`TableStreamFrame`/`BinaryStreamFrame` in `crush.proto`) is one
/// of these, one after another, with no frame-level wrapper beyond the length
/// prefix itself.
fn write_length_delimited(dest: &mut dyn Write, msg: &impl Message) -> CrushResult<()> {
    Ok(dest.write_all(&msg.encode_length_delimited_to_vec())?)
}

/// Reads one length-prefixed frame from `src`, or `Ok(None)` for a clean,
/// expected end of the frame sequence -- no bytes at all where a length prefix
/// was about to be read. An EOF *after* that point (mid length-prefix, or with
/// fewer payload bytes than the prefix promised) is a real error -- a truncated
/// stream, not a graceful end -- and is reported as one, via `read_exact`'s own
/// `UnexpectedEof`.
///
/// `prost::Message::decode_length_delimited` can't be reused directly for this:
/// it takes an in-memory `Buf` it already has the whole frame in, not a `Read`
/// it would need to pull an unknown number of bytes from first. The length
/// prefix itself is read one byte at a time for the same reason
/// `prost::encoding::decode_varint` can't be reused either (same `Buf`
/// requirement) -- varints are self-delimiting (the top bit of each byte says
/// whether another follows), so this is a direct, small reimplementation of
/// that, not a guess at the format.
///
/// `max_len`, when `Some`, is checked against the decoded length prefix
/// *before* `vec![0u8; len]` is ever allocated for the payload -- rejecting
/// immediately, with no allocation at all, if the caller-supplied length
/// claims more than that. This exists for `read_native_request_restricted`'s
/// sake: without it, a hostile length prefix (a handful of varint bytes
/// claiming a multi-gigabyte frame) would force a huge allocation attempt
/// long before any byte-counting `Read` wrapper around `src` ever gets a
/// chance to object to the *read* -- defeating a read-side byte cap entirely
/// for exactly the attack it exists to stop. Every other, non-restricted
/// caller passes `None` here and keeps its prior unbounded behavior
/// unchanged.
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
            return data_error("Truncated pup stream: expected more of a frame length");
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
                "pup frame length {} exceeds the {}-byte restricted-deserialization limit",
                len, max
            ));
        }
    }
    let mut buf = vec![0u8; len as usize];
    src.read_exact(&mut buf)?;
    M::decode(&buf[..]).map_err(|e| data_error::<()>(format!("Corrupt pup frame: {}", e)).unwrap_err())
        .map(Some)
}

/// A handle for `serialize_writer`'s own background write, if one was spawned
/// (only for a top-level `table_input_stream`/`binary_stream` -- see that
/// function's own doc comment). `join` is a no-op returning `Ok(())`
/// immediately for every other value, since nothing was ever spawned for it.
pub struct CompletionHandle(Option<thread::JoinHandle<CrushResult<()>>>);

impl CompletionHandle {
    fn done() -> Self {
        CompletionHandle(None)
    }

    fn spawned(handle: thread::JoinHandle<CrushResult<()>>) -> Self {
        CompletionHandle(Some(handle))
    }

    /// Blocks until the background write this handle stands for (if any) has
    /// finished, surfacing any error it hit.
    pub fn join(self) -> CrushResult<()> {
        match self.0 {
            None => Ok(()),
            Some(handle) => match handle.join() {
                Ok(res) => res,
                Err(_) => error("pup: background writer thread panicked"),
            },
        }
    }
}

/// Writes `value` to `destination`, returning a `CompletionHandle` to block on
/// for the real end of that write.
///
/// For every value except a bare, top-level `table_input_stream`/
/// `binary_stream` (nested inside something else -- e.g. a struct field, a
/// table cell -- is out of scope for now, and still goes through
/// `Value::materialize`'s own existing, eager, read-everything-into-memory-
/// first handling, unchanged), this writes a `StreamHeader{value: true}` frame
/// followed by one ordinary, already-fully-materialized `SerializedValue`
/// frame, synchronously, and returns an already-`done` handle: there is
/// nothing to wait for beyond the call itself having returned.
///
/// For the one case this is actually *for*, writing happens on a newly spawned
/// thread instead: a `StreamHeader{table: ...}`/`StreamHeader{binary: true}`
/// frame, then one `TableStreamFrame`/`BinaryStreamFrame` per row/chunk as they
/// actually arrive from `value`'s own producer, however long that legitimately
/// takes (the entire reason this exists -- see `crush::builtins::control::
/// schedule`'s own doc comment for a producer that deliberately paces its
/// output over real time). The returned handle is how a caller learns when
/// that's actually finished and whether it succeeded, without having to block
/// its own thread on it immediately.
pub fn serialize_writer(
    value: Value,
    destination: impl Write + Send + 'static,
) -> CrushResult<CompletionHandle> {
    serialize_writer_boxed(value, Box::new(destination))
}

fn serialize_writer_boxed(
    value: Value,
    mut destination: Box<dyn Write + Send>,
) -> CrushResult<CompletionHandle> {
    match value {
        Value::TableInputStream(stream) => {
            let handle = thread::Builder::new()
                .name("pup-stream-writer".to_string())
                .spawn(move || write_table_stream(stream, destination))?;
            Ok(CompletionHandle::spawned(handle))
        }
        Value::BinaryInputStream(reader) => {
            let handle = thread::Builder::new()
                .name("pup-stream-writer".to_string())
                .spawn(move || write_binary_stream(reader, destination))?;
            Ok(CompletionHandle::spawned(handle))
        }
        other => {
            serialize_writer_sync(other, destination.as_mut())?;
            Ok(CompletionHandle::done())
        }
    }
}

/// Writes the leading marker byte every `crush --pup` child process's own
/// stdin starts with (see `execute::pup`'s own doc comment), saying whether a
/// second, forwarded pipeline-input value follows the command -- then the
/// command itself. Every caller that spawns such a child (`users.rs`'s own
/// `do`, `remote.rs`'s own `exec`/`pexec`) writes exactly this before
/// anything else; `remote.rs` always passes `has_input: false`, since SSH
/// remote exec doesn't forward pipeline input (a separate feature, not yet
/// built). `has_input: true` callers still owe `destination` the actual
/// input value afterward, via `serialize_writer` -- this call never writes
/// it itself.
pub fn write_pup_command(
    command: Value,
    has_input: bool,
    destination: &mut dyn Write,
) -> CrushResult<()> {
    destination.write_all(&[if has_input { 1 } else { 0 }])?;
    serialize_writer_sync(command, destination)
}

/// Writes a single *ordinary* value (never a top-level table/binary stream;
/// errors on one of those instead of silently materializing it) to
/// `destination`, synchronously, without taking ownership of it -- for a
/// caller writing more than one pup value to the same destination in
/// sequence, e.g. `users.rs`'s own `do`, writing the closure to run and then
/// optionally its own input value. `serialize_writer` is the one to use for
/// the final value written to a given destination (the only one allowed to
/// actually be a stream, since a background thread may end up owning the
/// destination to keep writing more after this returns).
pub fn serialize_writer_sync(value: Value, destination: &mut dyn Write) -> CrushResult<()> {
    match &value {
        Value::TableInputStream(_) | Value::BinaryInputStream(_) => {
            return data_error("Can't synchronously serialize a stream -- use serialize_writer");
        }
        _ => {}
    }
    let header = model::StreamHeader {
        kind: Some(model::stream_header::Kind::Value(true)),
    };
    write_length_delimited(destination, &header)?;
    let sv = build_serialized_value(value)?;
    write_length_delimited(destination, &sv)
}

/// `serialize_writer`'s own background path for a top-level `table_input_stream`
/// -- writes the `TableStreamHeader` (the stream's own column types, which are
/// known upfront) first, then one `TableStreamFrame` per row as it actually
/// arrives, until a clean end of stream. A row that fails to materialize, or a
/// genuine (not clean-end-of-stream) error reading the next one, is reported as
/// an `error`-bodied frame before this returns it as this thread's own result --
/// see `read_table_stream`'s matching doc comment for why the reading side needs
/// that distinguished from a bare, early disconnection.
fn write_table_stream(
    stream: Arc<crate::lang::pipe::TableInputStream>,
    mut destination: Box<dyn Write + Send>,
) -> CrushResult<()> {
    let mut header_state = new_serialization_state();
    let mut header = model::TableStreamHeader::default();
    for column_type in stream.types() {
        let idx = column_type.serialize(&mut header.elements, &mut header_state)?;
        header.column_types.push(idx as u64);
    }
    let stream_header = model::StreamHeader {
        kind: Some(model::stream_header::Kind::Table(header)),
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
        let mut row_state = new_serialization_state();
        let mut elements = Vec::new();
        let root = match row.serialize(&mut elements, &mut row_state) {
            Ok(root) => root as u64,
            Err(e) => return report_table_error(destination.as_mut(), e),
        };
        let frame = model::TableStreamFrame {
            body: Some(model::table_stream_frame::Body::Row(SerializedValue {
                root,
                elements,
            })),
        };
        write_length_delimited(destination.as_mut(), &frame)?;
    }
}

fn report_table_error(destination: &mut dyn Write, e: crate::lang::errors::CrushError) -> CrushResult<()> {
    let frame = model::TableStreamFrame {
        body: Some(model::table_stream_frame::Body::Error(e.message())),
    };
    write_length_delimited(destination, &frame)?;
    Err(e)
}

/// `serialize_writer`'s own background path for a top-level `binary_stream` --
/// same shape as `write_table_stream`, just chunked bytes instead of rows.
fn write_binary_stream(
    mut reader: Box<dyn BinaryReader + Send + Sync>,
    mut destination: Box<dyn Write + Send>,
) -> CrushResult<()> {
    let header = model::StreamHeader {
        kind: Some(model::stream_header::Kind::Binary(true)),
    };
    write_length_delimited(destination.as_mut(), &header)?;

    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) => {
                let frame = model::BinaryStreamFrame {
                    body: Some(model::binary_stream_frame::Body::Error(e.to_string())),
                };
                write_length_delimited(destination.as_mut(), &frame)?;
                return Err(e.into());
            }
        };
        let frame = model::BinaryStreamFrame {
            body: Some(model::binary_stream_frame::Body::Chunk(buf[..n].to_vec())),
        };
        write_length_delimited(destination.as_mut(), &frame)?;
    }
}

/// Reads one value from `source`, written by `serialize_writer`.
///
/// For an ordinary value (see that function's own doc comment), this reads
/// both of its frames synchronously and returns the fully decoded value, same
/// as before the incremental format existed.
///
/// For a top-level `table_input_stream`/`binary_stream`, only the header is
/// read synchronously (it's small, and has to be read before this can return
/// *anything*, including the stream handle itself) -- a background thread is
/// spawned to read the row/chunk frames that follow as they actually arrive
/// and feed them into a fresh stream pair (`pipe::streams`/`binary_channel`),
/// whose input half is returned immediately, well before that thread is done.
/// Consuming that returned stream to its own end is what surfaces the
/// background thread's eventual result, including a real error, via
/// `TableInputStream::with_producer`/`BinaryReader::set_producer` -- the same
/// mechanism a real crush job's own stream result already uses
/// (`with_producer_job`/`set_producer_job`), just handed a plain thread-join
/// closure instead of a job-join one, since this thread isn't a tracked crush
/// job at all.
pub fn deserialize_reader(source: impl Read + Send + 'static, env: &Scope) -> CrushResult<Value> {
    deserialize_reader_impl(source, env, None)
}

/// `max_len`-threading counterpart to `deserialize_reader`, used by
/// `read_native_request_restricted` (via `read_native_request_impl`) to
/// apply a pre-allocation length cap to every frame this may read --
/// see `read_length_delimited`'s own doc comment for why. `None` here
/// reproduces `deserialize_reader`'s own prior, unbounded behavior exactly.
fn deserialize_reader_impl(
    source: impl Read + Send + 'static,
    env: &Scope,
    max_len: Option<usize>,
) -> CrushResult<Value> {
    deserialize_reader_boxed(Box::new(source), env, max_len)
}

fn deserialize_reader_boxed(
    mut source: Box<dyn Read + Send>,
    env: &Scope,
    max_len: Option<usize>,
) -> CrushResult<Value> {
    let Some(header) = read_length_delimited::<model::StreamHeader>(source.as_mut(), max_len)?
    else {
        return data_error("Empty pup stream");
    };
    match header.kind {
        Some(model::stream_header::Kind::Table(table_header)) => {
            read_table_stream(table_header, source, env, max_len)
        }
        Some(model::stream_header::Kind::Binary(_)) => read_binary_stream(source, max_len),
        Some(model::stream_header::Kind::Value(_)) | None => {
            deserialize_value_frame(source.as_mut(), env, max_len)
        }
    }
}

fn deserialize_value_frame(
    source: &mut dyn Read,
    env: &Scope,
    max_len: Option<usize>,
) -> CrushResult<Value> {
    let Some(sv) = read_length_delimited::<SerializedValue>(source, max_len)? else {
        return data_error("Truncated pup stream: missing its one value frame");
    };
    let mut state = new_deserialization_state(env);
    Value::deserialize(sv.root as usize, &sv.elements, &mut state)
}

/// Reads a single *ordinary* value (the `StreamHeader` frame must say `value`,
/// never `table`/`binary`) from `source`, synchronously, without taking
/// ownership of it -- the reading counterpart to `serialize_writer_sync`, for
/// a caller reading more than one pup value off the same source in sequence.
/// `deserialize_reader` is the one to use for the final value read from a
/// given source (the only one allowed to actually be a stream, since a
/// background thread may end up owning the source to keep reading more after
/// this returns).
pub fn deserialize_reader_sync(source: &mut dyn Read, env: &Scope) -> CrushResult<Value> {
    deserialize_reader_sync_impl(source, env, None)
}

/// `max_len`-threading counterpart to `deserialize_reader_sync` -- see
/// `deserialize_reader_impl`'s doc comment.
fn deserialize_reader_sync_impl(
    source: &mut dyn Read,
    env: &Scope,
    max_len: Option<usize>,
) -> CrushResult<Value> {
    let Some(header) = read_length_delimited::<model::StreamHeader>(source, max_len)? else {
        return data_error("Empty pup stream");
    };
    match header.kind {
        Some(model::stream_header::Kind::Value(_)) | None => {
            deserialize_value_frame(source, env, max_len)
        }
        _ => data_error("Expected an ordinary (non-stream) value here"),
    }
}

/// Writes a native command's own request frame to `destination`: a small
/// `NativeCommandRequest{has_input}` header saying whether a forwarded
/// pipeline-input value will follow, then the already-bound `arguments`
/// struct (always a `Value::Struct`, never a stream, so
/// `serialize_writer_sync` is exactly right for it).
///
/// This function does *not* write the input value itself -- exactly like
/// `write_pup_command` (its template), which only ever writes its own small
/// command value and leaves any forwarded input for the caller to write
/// separately. That's because the possibly-streaming input value needs
/// `serialize_writer`, which requires an *owned* `impl Write + Send +
/// 'static` destination (so it can hand a real stream off to a background
/// thread) -- something a borrowed `&mut dyn Write` parameter can never
/// provide. The caller, which holds the real owned destination (e.g. a
/// child process's stdin), is responsible for calling
/// `serialize_writer(input_value, owned_destination)` itself afterward when
/// `has_input` is true -- exactly like `users.rs`'s `do` does for the pup
/// protocol's own command+input pair.
pub fn write_native_request(
    arguments: Value,
    has_input: bool,
    destination: &mut dyn Write,
) -> CrushResult<()> {
    let request = model::NativeCommandRequest { has_input };
    write_length_delimited(destination, &request)?;
    serialize_writer_sync(arguments, destination)
}

/// The receiving-side counterpart to `write_native_request` -- what a real
/// native command implementation does on startup: read the
/// `NativeCommandRequest` frame, then the arguments struct, then, if
/// `has_input` said so, the forwarded pipeline-input value (which, unlike the
/// writing side above, *is* read via the full `deserialize_reader`, since
/// the reading side owns `source` outright and so can take the
/// background-thread path for a genuine stream).
pub fn read_native_request(
    source: impl Read + Send + 'static,
    env: &Scope,
) -> CrushResult<(Value, Option<Value>)> {
    read_native_request_impl(source, env, None)
}

/// `max_len`-threading counterpart to `read_native_request`, used by
/// `read_native_request_restricted` to apply a pre-allocation length cap
/// (see `read_length_delimited`'s own doc comment) to every frame this
/// reads -- the request header, the arguments struct's own frame(s), and
/// the input value's frame(s) if present. `None` here reproduces
/// `read_native_request`'s own prior, unbounded behavior exactly.
fn read_native_request_impl(
    mut source: impl Read + Send + 'static,
    env: &Scope,
    max_len: Option<usize>,
) -> CrushResult<(Value, Option<Value>)> {
    let Some(request) =
        read_length_delimited::<model::NativeCommandRequest>(&mut source, max_len)?
    else {
        return data_error("Empty native command request");
    };
    let arguments = deserialize_reader_sync_impl(&mut source, env, max_len)?;
    let input = if request.has_input {
        Some(deserialize_reader_impl(source, env, max_len)?)
    } else {
        None
    };
    Ok((arguments, input))
}

/// The combined byte budget `read_native_request_restricted` enforces across
/// the *entire* read (request header, arguments struct, and input value
/// frames alike) -- see that function's own doc comment and the plan's
/// Global Constraints.
const RESTRICTED_REQUEST_BYTE_CAP: usize = 1024;

/// A `Read` wrapper that hard-fails (rather than silently truncating) once
/// more than `limit` bytes total have been pulled through it -- the
/// mechanism `read_native_request_restricted` uses to enforce its combined
/// byte cap on the *entire* read, header frames included, regardless of how
/// deep into deserialization the budget happens to run out. Every `read`
/// call is itself bounded to at most the remaining budget, so the
/// underlying reader is never asked for more than `limit` bytes total; once
/// the budget hits zero, any further `read` call -- even one that would
/// otherwise have cleanly hit the underlying reader's own EOF -- is treated
/// as cap-exceeded and reported as a hard `io::Error`, not a clean `Ok(0)`.
struct ByteCappedReader<R> {
    inner: R,
    remaining: usize,
}

impl<R: Read> ByteCappedReader<R> {
    fn new(inner: R, limit: usize) -> Self {
        ByteCappedReader {
            inner,
            remaining: limit,
        }
    }
}

impl<R: Read> Read for ByteCappedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Other,
                format!(
                    "native command restricted deserialization: exceeded the {}-byte cap",
                    RESTRICTED_REQUEST_BYTE_CAP
                ),
            ));
        }
        let allowed = buf.len().min(self.remaining);
        let n = self.inner.read(&mut buf[..allowed])?;
        self.remaining -= n;
        Ok(n)
    }
}

/// The Global Constraints' own setuid restricted-deserialization allowlist:
/// every `ValueType` a native command process running setuid is willing to
/// accept from its caller, independent of whatever the caller's own
/// client-side binding already checked. Every member here is a scalar leaf
/// by construction -- nothing in this list can itself nest another value --
/// which is exactly why the value-level check below never needs to recurse.
fn is_restricted_allowed_type(value_type: &ValueType) -> bool {
    matches!(
        value_type,
        ValueType::Integer
            | ValueType::Float
            | ValueType::Bool
            | ValueType::Duration
            | ValueType::Time
            | ValueType::String
            | ValueType::File
            | ValueType::Glob
            | ValueType::Regex
    )
}

/// Checks a single scalar value (the input value, or one field of the
/// arguments struct) against the restricted-mode allowlist, rejecting hard
/// on the first disallowed type found.
fn check_restricted_scalar(value: &Value) -> CrushResult<()> {
    let value_type = value.value_type();
    if is_restricted_allowed_type(&value_type) {
        Ok(())
    } else {
        data_error(format!(
            "Native command restricted deserialization: disallowed value type `{}`",
            value_type
        ))
    }
}

/// Checks the already-deserialized arguments value against the
/// restricted-mode allowlist: the struct wrapper itself is always expected
/// (it's how `bind_native_arguments` hands arguments over, not something a
/// caller can choose), so only its own fields -- one level deep, since
/// nothing allowed can nest -- are checked individually.
///
/// Before checking fields, this also rejects outright if the struct has a
/// `parent` link at all. `Value::Struct` supports an inheritance-style
/// `parent: Option<Struct>` (see `crush-lang/src/data/struct.rs`), and pup
/// deserialization faithfully reconstructs an attacker-supplied parent
/// struct from the wire (`Struct::deserialize` in `struct_serializer.rs`;
/// see its own test `struct_parent_survives_pup_round_trip` confirming the
/// round trip). A parent's fields stay reachable through the struct's
/// ordinary accessors -- `Struct::get()` and `Struct::map()`/`fill_map()`
/// both walk the parent chain -- so without this check, a crafted request
/// could carry an innocuous local field (passing the loop below trivially)
/// while hiding a `Command`/`List`/stream value in its parent, invisible to
/// `local_elements()` but handed back unchecked to any caller that reads it
/// by name afterward. The trusted binding path (`bind_native_arguments`)
/// never sets a parent on the arguments struct it builds, so this costs
/// nothing for an honest caller.
fn check_restricted_arguments(arguments: &Value) -> CrushResult<()> {
    let Value::Struct(s) = arguments else {
        return data_error(
            "Native command restricted deserialization: arguments value must be a struct",
        );
    };
    if s.parent().is_some() {
        return data_error(
            "Native command restricted deserialization: arguments struct must not have a parent",
        );
    }
    for (name, field_value) in s.local_elements() {
        if let Err(e) = check_restricted_scalar(&field_value) {
            return data_error(format!("argument `{}`: {}", name, e.message()));
        }
    }
    Ok(())
}

/// The setuid-safe counterpart to `read_native_request`: same contract (same
/// signature, same frame sequence read off `source`), but every value this
/// reads -- the arguments struct's own field values, and the separate input
/// value if `has_input` said one follows -- is independently checked against
/// the Global Constraints' restricted-deserialization allowlist (integer,
/// float, bool, duration, time, string, file, glob, regex -- nothing else,
/// no containers, no closures, no streams) and a combined 1024-byte cap
/// across the entire read, failing hard on the first violation rather than
/// fully deserializing and only checking afterward.
///
/// This exists because a native command detected as setuid-eligible must
/// never trust that its caller's own client-side argument binding already
/// enforced these rules -- a malicious or buggy caller must not be able to
/// make a setuid process deserialize a closure, a list, a struct, or a
/// stream just by skipping or tampering with that client-side check. This
/// is that independent, receiving-side enforcement; see the plan's Review
/// Focus for Task 6.
///
/// The byte cap is enforced two ways, together: a `ByteCappedReader` wraps
/// `source` *before* any frame is read (the `NativeCommandRequest` header
/// included), hard-failing once more than `RESTRICTED_REQUEST_BYTE_CAP`
/// bytes have actually been *read* through it in total; and every
/// length-prefixed frame read along the way (via `read_native_request_impl`,
/// which threads `Some(RESTRICTED_REQUEST_BYTE_CAP)` down to every
/// `read_length_delimited` call it reaches) is also checked against that
/// same cap *before* its payload buffer is ever allocated -- see
/// `read_length_delimited`'s own doc comment. Without that second check, a
/// hostile length prefix alone (claiming e.g. a multi-gigabyte frame, in
/// just a handful of varint bytes) could force a huge allocation attempt
/// long before the byte-counting wrapper's own read-counting ever got a
/// chance to object -- defeating the cap for exactly the attack it exists
/// to prevent. The type check runs only one level deep -- every field of
/// the arguments struct, and the input value itself -- which is sufficient
/// because every allowed type is a scalar leaf; no recursion into the check
/// is needed or possible for anything that could actually get past the
/// allowlist.
pub fn read_native_request_restricted(
    source: impl Read + Send + 'static,
    env: &Scope,
) -> CrushResult<(Value, Option<Value>)> {
    let capped = ByteCappedReader::new(source, RESTRICTED_REQUEST_BYTE_CAP);
    let (arguments, input) =
        read_native_request_impl(capped, env, Some(RESTRICTED_REQUEST_BYTE_CAP))?;
    check_restricted_arguments(&arguments)?;
    if let Some(input_value) = &input {
        check_restricted_scalar(input_value)?;
    }
    Ok((arguments, input))
}

/// The actual dispatch decision `read_native_request_auto` makes, factored out
/// to its own pure function purely so that decision is independently testable
/// without this process ever having to actually *be* setuid -- mirroring
/// `crush-lang/src/command/native_exec.rs`'s own `is_owned_by_root`/
/// `has_safe_permission_bits`/`has_setuid_bit` pattern of splitting a
/// privilege-dependent check into a plain function over raw inputs, so a test
/// can simply construct whatever `Uid` pair it wants to exercise rather than
/// needing a real root-owned fixture (which that module's own tests note is
/// never actually available to a test process either).
///
/// This plain euid/uid comparison is deliberately kept as its own named
/// check (rather than folded away) even though it's no longer the *only*
/// thing `read_native_request_auto` consults -- see
/// `is_security_relevant_exec`'s own doc comment just below for the other
/// half, and `read_native_request_auto_with_uids` for how the two combine.
/// On its own, this comparison misses two real deployments: setgid installs,
/// and -- the sharper gap -- a Linux binary installed via file capabilities
/// (`setcap cap_net_raw+ep`, the actual, standard way `ping` itself ships on
/// most Linux distributions today, this whole feature's own named
/// motivating example): a capability-elevated exec always has
/// `geteuid() == getuid()`, so this check alone would never trigger the
/// restricted path for that case at all.
fn is_running_setuid(effective_uid: nix::unistd::Uid, real_uid: nix::unistd::Uid) -> bool {
    effective_uid != real_uid
}

/// Returns whether the OS marked *this process itself* as "security-relevant"
/// at exec time -- the primitive that actually covers setuid, setgid, AND
/// (on Linux) file-capability-elevated execs uniformly, which the plain
/// `is_running_setuid` euid/uid comparison above cannot: a Linux binary
/// installed via `setcap cap_net_raw+ep` (the standard, modern way `ping`
/// itself is installed on most Linux distributions today -- this feature's
/// own named motivating example) always has `geteuid() == getuid()`, so that
/// comparison alone would never catch it, even though the kernel granted
/// this process elevated capabilities at exec time exactly as it would for
/// a setuid-root exec.
///
/// - **Linux**: `getauxval(AT_SECURE)` -- the kernel sets the `AT_SECURE`
///   auxv entry to nonzero at exec time whenever the exec crossed a
///   privilege boundary (setuid, setgid, or a file-capability-elevated
///   exec), specifically so a security-conscious program (historically
///   glibc itself, for things like `LD_PRELOAD` sanitization) can detect
///   that uniformly without separately re-deriving it from uids/gids/caps.
///   That's exactly the uniform signal this function wants.
/// - **macOS/BSD**: `issetugid()` -- the standard, documented equivalent
///   there (no file-capabilities concept exists on those platforms, so it
///   only needs to cover setuid/setgid).
/// - **Elsewhere**: neither primitive is available, so this falls back to
///   `false` -- harmless, since `read_native_request_auto_with_uids` below
///   combines this with the plain `is_running_setuid` euid/uid check too;
///   `false` here just means this half contributes nothing extra on a
///   platform with no such mechanism, not that detection is disabled
///   entirely.
#[cfg(target_os = "linux")]
fn is_security_relevant_exec() -> bool {
    // Safety: `getauxval` has no preconditions -- it's always safe to call
    // with any `c_ulong` type, including a well-known auxv type like
    // `AT_SECURE` on a kernel too old to have ever set it explicitly
    // (returns 0 in that case, the same as "not security-relevant").
    unsafe { nix::libc::getauxval(nix::libc::AT_SECURE) != 0 }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
fn is_security_relevant_exec() -> bool {
    // Safety: `issetugid()` takes no arguments and has no preconditions.
    unsafe { nix::libc::issetugid() != 0 }
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "ios",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
)))]
fn is_security_relevant_exec() -> bool {
    false
}

/// Reads a native command's own request off `source`, automatically choosing
/// between the plain, unrestricted `read_native_request` and the setuid-safe
/// `read_native_request_restricted` based on whether *this process itself* is
/// currently running under some kind of privilege elevation -- checked
/// independently here, at read time, via `nix::unistd::geteuid()`/`getuid()`
/// (the same real, current idiom `native_exec.rs` already establishes for its
/// own, differently-scoped setuid-eligibility check: a target *file's* mode
/// bits and ownership, checked by the process about to exec it -- this is the
/// complementary check, a process examining its *own* live privilege state)
/// **and** the platform's own "was this exec security-relevant"
/// primitive (`is_security_relevant_exec`, above) -- the former alone misses
/// setgid and, critically, Linux file-capability installs (see that
/// function's own doc comment for why that's not a theoretical gap: it's
/// literally how this feature's own named motivating example, `ping`, is
/// typically installed on a modern Linux system). Either signal alone is
/// enough to take the restricted path; this is the only way a native command
/// binary can ever know at runtime whether it's actually running elevated
/// right now, regardless of what its caller claims or already validated.
///
/// This is the single call a native command author should actually reach
/// for, rather than either reading function directly: it means a native
/// command that's never installed setuid/setgid/capability-elevated behaves
/// exactly as it always did (the plain, unrestricted path), while one an
/// administrator *does* install elevated automatically gets the restricted,
/// self-defending path with no further code required -- the whole point
/// being that this decision must never be left to whatever the calling side
/// already decided or validated; see this module's own
/// `read_native_request_restricted` doc comment and the design background in
/// `docs/superpowers/plans/native-command-hardening-report.md`.
pub fn read_native_request_auto(
    source: impl Read + Send + 'static,
    env: &Scope,
) -> CrushResult<(Value, Option<Value>)> {
    read_native_request_auto_with_uids(
        source,
        env,
        nix::unistd::geteuid(),
        nix::unistd::getuid(),
        is_security_relevant_exec(),
    )
}

/// `read_native_request_auto`'s own implementation, with the two `Uid`s and
/// the `is_security_relevant_exec()` result it would otherwise read live
/// taken as explicit parameters instead. Exists purely so a test can
/// exercise the *entire* dispatch end-to-end -- confirming a disallowed
/// value is actually rejected on each simulated-elevated path and actually
/// accepted on the simulated-ordinary path, not just that `is_running_setuid`
/// or `is_security_relevant_exec` individually return the right bool in
/// isolation -- without this test process ever needing to really be
/// setuid/setgid/capability-elevated (which, same as every privilege-dependent
/// test elsewhere in this codebase, e.g. `native_exec.rs`'s own
/// setuid-eligibility tests, it never can be). `security_relevant` is this
/// module's parallel test seam for `is_security_relevant_exec()`'s own live
/// platform check, mirroring the existing `effective_uid`/`real_uid`
/// injection seam for `geteuid()`/`getuid()` -- that live check has no
/// uid-like parameters of its own to construct a fake value from, so it
/// needs its own injectable boolean rather than reusing the uid seam.
fn read_native_request_auto_with_uids(
    source: impl Read + Send + 'static,
    env: &Scope,
    effective_uid: nix::unistd::Uid,
    real_uid: nix::unistd::Uid,
    security_relevant: bool,
) -> CrushResult<(Value, Option<Value>)> {
    if is_running_setuid(effective_uid, real_uid) || security_relevant {
        read_native_request_restricted(source, env)
    } else {
        read_native_request(source, env)
    }
}

/// Writes a native command's own response frame to `destination`: on
/// `Ok(v)`, a `NativeCommandResponse{outcome: Ok(true)}` header -- nothing
/// else; on `Err(e)`, a `NativeCommandResponse{outcome: Error(e.message())}`
/// header and nothing further -- there is no result value to send in that
/// case either.
///
/// This function never writes the result value `v` itself. An error message
/// is a plain string, never a stream, so that half genuinely needs no
/// change -- but the success value `v` may legitimately be a real top-level
/// stream (a native command's result can be a table/binary stream, meant to
/// be read incrementally), and writing *that* needs `serialize_writer`,
/// which requires an owned `impl Write + Send + 'static` destination (to
/// hand a real stream off to a background thread) -- something this
/// function's borrowed `&mut dyn Write` parameter can never provide. The
/// caller, which holds the real owned destination, is responsible for
/// calling `serialize_writer(v, owned_destination)` itself afterward when
/// the outcome is `Ok` -- exactly like `users.rs`'s `do` does for the pup
/// protocol's own command+input pair.
pub fn write_native_response(result: CrushResult<Value>, destination: &mut dyn Write) -> CrushResult<()> {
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

/// The receiving-side counterpart to `write_native_response`. On an `error`
/// outcome, turns it directly into a `command_error` -- there is never a
/// result value to read in that case. On an `ok` outcome, reads the result
/// value via `deserialize_reader` (this side owns `source` outright, so a
/// genuine stream result value is fully supported here even though the
/// writing side above can't produce one). A clean EOF before even the
/// response frame itself (the native command's own process exited without
/// writing anything at all) is reported as its own named error, not a bare,
/// confusing I/O error.
pub fn read_native_response(mut source: impl Read + Send + 'static, env: &Scope) -> CrushResult<Value> {
    let Some(response) = read_length_delimited::<model::NativeCommandResponse>(&mut source, None)?
    else {
        return data_error("Native command exited without writing a response");
    };
    match response.outcome {
        Some(model::native_command_response::Outcome::Error(msg)) => command_error(msg),
        Some(model::native_command_response::Outcome::Ok(_)) => deserialize_reader(source, env),
        None => data_error("Native command response had neither an ok nor an error outcome"),
    }
}

fn read_table_stream(
    header: model::TableStreamHeader,
    mut source: Box<dyn Read + Send>,
    env: &Scope,
    max_len: Option<usize>,
) -> CrushResult<Value> {
    let mut header_state = new_deserialization_state(env);
    let column_types: Vec<ColumnType> = header
        .column_types
        .iter()
        .map(|&idx| ColumnType::deserialize(idx as usize, &header.elements, &mut header_state))
        .collect::<CrushResult<_>>()?;
    let (output, input) = streams(column_types)?;
    let env = env.clone();
    let handle = thread::Builder::new()
        .name("pup-stream-reader".to_string())
        .spawn(move || -> CrushResult<()> {
            loop {
                let frame =
                    match read_length_delimited::<model::TableStreamFrame>(source.as_mut(), max_len) {
                        Ok(Some(frame)) => frame,
                        Ok(None) => return Ok(()),
                        Err(e) => return Err(e),
                    };
                match frame.body {
                    Some(model::table_stream_frame::Body::Row(sv)) => {
                        let mut state = new_deserialization_state(&env);
                        let row = Row::deserialize(sv.root as usize, &sv.elements, &mut state)?;
                        if output.send(row).is_err() {
                            // Downstream stopped reading early (e.g. `head`/`take`) --
                            // benign, same as everywhere else this pattern appears.
                            return Ok(());
                        }
                    }
                    Some(model::table_stream_frame::Body::Error(msg)) => return data_error(msg),
                    None => return data_error("Empty table stream frame"),
                }
            }
        })?;
    input.with_producer(move || match handle.join() {
        Ok(res) => res,
        Err(_) => error("pup: stream reader thread panicked"),
    });
    Ok(Value::TableInputStream(Arc::new(input)))
}

fn read_binary_stream(mut source: Box<dyn Read + Send>, max_len: Option<usize>) -> CrushResult<Value> {
    let (mut writer, mut reader) = binary_channel();
    let handle = thread::Builder::new()
        .name("pup-stream-reader".to_string())
        .spawn(move || -> CrushResult<()> {
            loop {
                let frame =
                    match read_length_delimited::<model::BinaryStreamFrame>(source.as_mut(), max_len) {
                        Ok(Some(frame)) => frame,
                        Ok(None) => return Ok(()),
                        Err(e) => return Err(e),
                    };
                match frame.body {
                    Some(model::binary_stream_frame::Body::Chunk(bytes)) => {
                        if writer.write_all(&bytes).is_err() {
                            return Ok(());
                        }
                    }
                    Some(model::binary_stream_frame::Body::Error(msg)) => return data_error(msg),
                    None => return data_error("Empty binary stream frame"),
                }
            }
        })?;
    reader.set_producer(Box::new(move || match handle.join() {
        Ok(res) => res,
        Err(_) => error("pup: stream reader thread panicked"),
    }));
    Ok(Value::BinaryInputStream(reader))
}

pub trait Serializable<T> {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<T>;
    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize>;
}

impl Serializable<AnyStr> for AnyStr {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<AnyStr> {
        Ok(AnyStr::Owned(ArcStr::deserialize(id, elements, state)?))
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        ArcStr::from(self.as_str()).serialize(elements, state)
    }
}

impl Serializable<ArcStr> for ArcStr {
    fn deserialize(
        id: usize,
        elements: &[Element],
        state: &mut DeserializationState,
    ) -> CrushResult<ArcStr> {
        match Value::deserialize(id, elements, state)? {
            Value::String(s) => Ok(s),
            _ => data_error("Expected string"),
        }
    }

    fn serialize(
        &self,
        elements: &mut Vec<Element>,
        state: &mut SerializationState,
    ) -> CrushResult<usize> {
        Value::String(self.clone()).serialize(elements, state)
    }
}

// `Value` implements `PartialEq` but deliberately not `Debug` (several of its
// variants -- `Scope`, `Command`, a cyclic `Struct`/`Dict`/`List` -- can't
// support a sensible, terminating `{:?}` in general), so these tests compare
// with plain `==`/`match` rather than `assert_eq!`/`unwrap_err()`, both of
// which would otherwise require `Value: Debug` to format a failure message.
/// A `Write` destination that's both cloneable and shares the same
/// underlying buffer across clones (via `Arc<Mutex<..>>`) -- used only by
/// the tests below so a single in-memory buffer can be handed to
/// `write_native_request`/`write_native_response` (as a borrowed `&mut dyn
/// Write`) and then, separately, to `serialize_writer` (which needs an
/// *owned* `impl Write + Send + 'static`), with both writes landing in the
/// same byte stream -- exactly the two-step pattern `users.rs`'s `do` uses
/// for the real pup protocol (`write_pup_command` then `serialize_writer`
/// into the same child-process stdin), just with a `Vec<u8>` standing in for
/// the stdin pipe.
#[cfg(test)]
#[derive(Clone)]
struct SharedBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

#[cfg(test)]
impl SharedBuf {
    fn new() -> Self {
        SharedBuf(std::sync::Arc::new(std::sync::Mutex::new(Vec::new())))
    }

    /// Snapshots the bytes written so far, for handing to a `Read` side.
    fn take(&self) -> Vec<u8> {
        self.0.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl Write for SharedBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod native_command_tests {
    use super::*;
    use crate::lang::errors::command_error;
    use std::io::Cursor;

    #[test]
    fn a_request_with_no_input_round_trips() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(vec![("host", Value::from("example.com"))], None));
        let mut buf = Vec::new();
        write_native_request(args.clone(), false, &mut buf).unwrap();
        let (read_args, read_input) = read_native_request(Cursor::new(buf), &env).unwrap();
        assert!(read_args == args);
        assert!(read_input.is_none());
    }

    #[test]
    fn a_request_with_input_round_trips() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(Vec::<(&str, Value)>::new(), None));
        let input = Value::from("piped in");
        let shared = SharedBuf::new();
        write_native_request(args.clone(), true, &mut shared.clone()).unwrap();
        serialize_writer(input.clone(), shared.clone())
            .unwrap()
            .join()
            .unwrap();
        let (_, read_input) = read_native_request(Cursor::new(shared.take()), &env).unwrap();
        assert!(read_input == Some(input));
    }

    #[test]
    fn a_successful_response_round_trips() {
        let env = Scope::create_root();
        let value = Value::from(42i128);
        let shared = SharedBuf::new();
        write_native_response(Ok(value.clone()), &mut shared.clone()).unwrap();
        serialize_writer(value.clone(), shared.clone())
            .unwrap()
            .join()
            .unwrap();
        let result = read_native_response(Cursor::new(shared.take()), &env).unwrap();
        assert!(result == value);
    }

    #[test]
    fn a_failure_response_becomes_a_crush_result_err() {
        let env = Scope::create_root();
        let mut buf = Vec::new();
        write_native_response(command_error("boom"), &mut buf).unwrap();
        let err = match read_native_response(Cursor::new(buf), &env) {
            Err(e) => e,
            Ok(_) => panic!("expected a command_error, got a value"),
        };
        assert_eq!(err.message(), "boom");
    }

    #[test]
    fn a_completely_empty_response_is_a_crush_result_err_not_a_panic() {
        let env = Scope::create_root();
        let err = match read_native_response(Cursor::new(Vec::new()), &env) {
            Err(e) => e,
            Ok(_) => panic!("expected an error, got a value"),
        };
        assert!(err.message().len() > 0); // exact wording is this task's own call
    }
}

#[cfg(test)]
mod restricted_native_request_tests {
    use super::*;
    use crate::lang::ast::source::{Source, SourceType};
    use crate::lang::command::CrushCommand;
    use crate::lang::job::Job;
    use std::io::Cursor;

    #[test]
    fn allowed_scalar_types_pass_through() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(
            vec![("n", Value::from(5i128)), ("s", Value::from("ok"))],
            None,
        ));
        let mut buf = Vec::new();
        write_native_request(args.clone(), false, &mut buf).unwrap();
        let (read_args, _) = read_native_request_restricted(Cursor::new(buf), &env).unwrap();
        assert!(read_args == args);
    }

    #[test]
    fn a_list_argument_is_rejected() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(
            vec![(
                "l",
                List::new(ValueType::Integer, vec![Value::from(1i128)]).into(),
            )],
            None,
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
    }

    #[test]
    fn a_closure_argument_is_rejected() {
        let env = Scope::create_root();
        let closure = <dyn CrushCommand>::closure_block(
            Arc::from(Vec::<Job>::new()),
            &env,
            Source::new(SourceType::Input, ""),
        );
        let args = Value::Struct(Struct::new(
            vec![("c", Value::Command(closure))],
            None,
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
    }

    #[test]
    fn a_stream_input_is_rejected() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(Vec::<(&str, Value)>::new(), None));
        let (output, input_stream) = streams(vec![ColumnType::new(
            "x",
            ValueType::Integer,
            "a column",
        )])
        .unwrap();
        drop(output);
        let stream_value = Value::TableInputStream(Arc::new(input_stream));
        let shared = SharedBuf::new();
        write_native_request(args, true, &mut shared.clone()).unwrap();
        serialize_writer(stream_value, shared.clone())
            .unwrap()
            .join()
            .unwrap();
        assert!(read_native_request_restricted(Cursor::new(shared.take()), &env).is_err());
    }

    /// Regression test for a Fix round 2 finding: the arguments struct's own
    /// `parent` chain is a wire-constructible bypass of
    /// `check_restricted_arguments`'s field loop. `Value::Struct` supports an
    /// inheritance-style `parent: Option<Struct>` link, and pup
    /// deserialization faithfully reconstructs an attacker-supplied parent
    /// from the wire (see `struct_serializer::struct_parent_survives_pup_round_trip`).
    /// Once deserialized, the parent's fields stay reachable through the
    /// struct's ordinary `get()`/`map()` accessors even though
    /// `local_elements()` (what `check_restricted_arguments` used to check
    /// exclusively) never sees them. This builds a struct with an innocuous
    /// local `Integer` field and a parent carrying a `Command` (closure) --
    /// exactly the shape that passed the old field-only check cleanly -- and
    /// confirms `read_native_request_restricted` rejects it outright.
    #[test]
    fn a_struct_with_a_disallowed_parent_is_rejected() {
        let env = Scope::create_root();
        let closure = <dyn CrushCommand>::closure_block(
            Arc::from(Vec::<Job>::new()),
            &env,
            Source::new(SourceType::Input, ""),
        );
        let parent = Struct::new(vec![("c", Value::Command(closure))], None);
        let args = Value::Struct(Struct::new(
            vec![("n", Value::from(5i128))],
            Some(parent),
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
    }

    /// Same bypass shape as above, but with a `List` in the parent instead
    /// of a `Command`, to confirm the fix isn't accidentally narrow to one
    /// disallowed type.
    #[test]
    fn a_struct_with_a_list_in_its_parent_is_rejected() {
        let env = Scope::create_root();
        let parent = Struct::new(
            vec![(
                "l",
                List::new(ValueType::Integer, vec![Value::from(1i128)]).into(),
            )],
            None,
        );
        let args = Value::Struct(Struct::new(
            vec![("n", Value::from(5i128))],
            Some(parent),
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
    }

    #[test]
    fn a_payload_over_1024_bytes_is_rejected() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(
            vec![("s", Value::from("x".repeat(2000)))],
            None,
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();
        assert!(read_native_request_restricted(Cursor::new(buf), &env).is_err());
    }

    /// Regression test for the finding in "Fix round 1": a malicious length
    /// prefix claiming a frame far larger than the 1024-byte restricted-mode
    /// cap must be rejected the instant that prefix is decoded -- *before*
    /// `read_length_delimited` ever reaches its `vec![0u8; len]` payload
    /// allocation, not just once the capped reader's own byte-counting
    /// eventually notices too many bytes were *read*. This writes only the
    /// hand-encoded varint length prefix itself (claiming a 10 GiB frame) and
    /// no payload bytes at all -- if the fix regressed back to checking only
    /// after allocating, this would either hang/abort attempting a 10 GiB
    /// allocation, or at best spend a very long time truncated-read-failing
    /// on a 10 GiB `read_exact` that can never succeed from an empty buffer.
    ///
    /// A bare `is_err()` plus an elapsed-time bound, as this test originally
    /// had, does *not* actually distinguish the fix from a reversion: with
    /// virtual-memory overcommit, `vec![0u8; 10_GiB]` itself returns near-
    /// instantly (the pages are never actually touched), and an unpopulated
    /// `Cursor` already returns `UnexpectedEof` immediately from the
    /// `read_exact` that follows, regardless of whether the length check
    /// in `read_length_delimited` runs before or after the allocation -- so
    /// the old assertions would pass identically even with the max-length
    /// check deleted. This asserts on the *specific* rejection reason
    /// instead: the exact message `read_length_delimited`'s own `max_len`
    /// check produces (see its `format!` call above --
    /// "pup frame length {len} exceeds the {max}-byte restricted-
    /// deserialization limit"). A reversion that instead fails later, for a
    /// different reason (e.g. a downstream `UnexpectedEof` from
    /// `read_exact`, which is what a reverted build actually produces here),
    /// now produces a different, distinguishable message and this test
    /// fails loudly instead of accidentally passing. The `elapsed` bound is
    /// kept as a secondary, coarse guard on top of that.
    #[test]
    fn a_huge_length_prefix_is_rejected_before_allocating() {
        let env = Scope::create_root();

        // Hand-encode a protobuf varint length prefix claiming a 10 GiB
        // frame -- no `M::encode_length_delimited_to_vec()` call here, since
        // that would require actually materializing a message anywhere near
        // that size first.
        let huge_len: u64 = 10 * 1024 * 1024 * 1024; // 10 GiB
        let mut buf = Vec::new();
        let mut remaining = huge_len;
        loop {
            let mut byte = (remaining & 0x7f) as u8;
            remaining >>= 7;
            if remaining != 0 {
                byte |= 0x80;
            }
            buf.push(byte);
            if remaining == 0 {
                break;
            }
        }
        // Deliberately no payload bytes follow -- the rejection must come
        // from the length prefix alone, never from attempting to read (or
        // allocate for) the claimed payload.
        assert!(buf.len() < 16);

        let start = std::time::Instant::now();
        let result = read_native_request_restricted(Cursor::new(buf), &env);
        let elapsed = start.elapsed();

        let err = match result {
            Err(e) => e,
            Ok(_) => panic!("expected a huge claimed length to be rejected, got Ok"),
        };
        let msg = err.message();
        assert!(
            msg.contains("exceeds the") && msg.contains("restricted-deserialization limit"),
            "expected the pre-allocation max-length check's own rejection message \
             (\"pup frame length N exceeds the 1024-byte restricted-deserialization \
             limit\"), got: {:?} -- a reversion to checking only after allocating would \
             instead surface a different error (e.g. an UnexpectedEof from read_exact on \
             the empty payload, or an allocation failure), which this assertion is meant \
             to catch",
            msg
        );
        assert!(
            elapsed < std::time::Duration::from_secs(5),
            "rejecting an oversized length prefix took {:?} -- suspiciously long for a check \
             that's supposed to happen before any allocation or read of the claimed payload",
            elapsed
        );
    }

    /// `is_running_setuid` is the whole decision `read_native_request_auto`
    /// makes, reduced to a pure function over two plain `Uid`s -- this never
    /// needs a real root-owned process to exercise, same as
    /// `native_exec.rs`'s own `is_owned_by_root`/`has_setuid_bit` tests.
    #[test]
    fn is_running_setuid_compares_effective_and_real_uid() {
        let root = nix::unistd::Uid::from_raw(0);
        let unprivileged = nix::unistd::Uid::from_raw(1000);
        let other_unprivileged = nix::unistd::Uid::from_raw(1001);

        // A real setuid-root process: effective uid 0, real uid the invoking
        // (unprivileged) user.
        assert!(is_running_setuid(root, unprivileged));
        // Any other mismatched pair, not just the root case, still counts.
        assert!(is_running_setuid(unprivileged, other_unprivileged));
        // An ordinary, non-setuid process: the two always match, whoever is
        // running it.
        assert!(!is_running_setuid(root, root));
        assert!(!is_running_setuid(unprivileged, unprivileged));
    }

    /// End-to-end confirmation that `read_native_request_auto` actually
    /// *dispatches* correctly, not just that `is_running_setuid`'s own bool
    /// comes out right in isolation: with simulated mismatched uids (the
    /// setuid case), a disallowed `List` argument must be rejected exactly
    /// like a direct `read_native_request_restricted` call would reject it;
    /// with matching uids and `security_relevant = false` (the ordinary
    /// case), the exact same bytes must be accepted exactly like a direct
    /// `read_native_request` call would accept them. This is
    /// `read_native_request_auto`'s own real implementation
    /// (`read_native_request_auto_with_uids`) exercised with injected `Uid`s
    /// standing in for `geteuid()`/`getuid()` -- this test process's own real
    /// uids are never touched. See
    /// `read_native_request_auto_dispatches_on_simulated_security_relevant_exec`
    /// just below for the other half of the dispatch decision (matching
    /// uids, but the OS-level "security relevant" signal set anyway -- the
    /// setgid/file-capability case this euid/uid comparison alone can't
    /// see).
    #[test]
    fn read_native_request_auto_dispatches_on_simulated_setuid_state() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(
            vec![(
                "l",
                List::new(ValueType::Integer, vec![Value::from(1i128)]).into(),
            )],
            None,
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();

        let root = nix::unistd::Uid::from_raw(0);
        let unprivileged = nix::unistd::Uid::from_raw(1000);

        // Simulated setuid: euid != uid -> restricted path -> the List is rejected.
        let setuid_result = read_native_request_auto_with_uids(
            Cursor::new(buf.clone()),
            &env,
            root,
            unprivileged,
            false,
        );
        assert!(setuid_result.is_err());

        // Simulated ordinary invocation: euid == uid, and the OS-level
        // "security relevant" signal is also off -> plain path -> the exact
        // same List is accepted unchanged.
        let (ordinary_args, _) = read_native_request_auto_with_uids(
            Cursor::new(buf),
            &env,
            unprivileged,
            unprivileged,
            false,
        )
        .unwrap();
        match ordinary_args {
            Value::Struct(s) => {
                assert!(matches!(s.get("l"), Some(Value::List(_))));
            }
            _ => panic!("expected a struct"),
        }
    }

    /// The complementary half of the dispatch decision from the test just
    /// above: matching euid/uid (so `is_running_setuid` alone would say
    /// "not elevated"), but the OS-level "security relevant" signal
    /// (`is_security_relevant_exec`, injected here via the
    /// `security_relevant` parameter rather than this test process's own
    /// real, unprivileged exec state) says otherwise -- exactly the real
    /// setgid/Linux-file-capability case a review found the old,
    /// euid/uid-only check could never detect, since a capability-elevated
    /// exec always has `geteuid() == getuid()`. Confirms the restricted path
    /// is genuinely reachable through *this* signal alone, not just through
    /// a uid mismatch.
    #[test]
    fn read_native_request_auto_dispatches_on_simulated_security_relevant_exec() {
        let env = Scope::create_root();
        let args = Value::Struct(Struct::new(
            vec![(
                "l",
                List::new(ValueType::Integer, vec![Value::from(1i128)]).into(),
            )],
            None,
        ));
        let mut buf = Vec::new();
        write_native_request(args, false, &mut buf).unwrap();

        let unprivileged = nix::unistd::Uid::from_raw(1000);

        // Matching uids (no setuid by the old check's own measure), but the
        // OS says this exec was security-relevant anyway -> restricted path
        // -> the List is rejected.
        let result = read_native_request_auto_with_uids(
            Cursor::new(buf),
            &env,
            unprivileged,
            unprivileged,
            true,
        );
        assert!(
            result.is_err(),
            "a capability/setgid-style security-relevant exec (simulated here with matching \
             uids but security_relevant = true) must still take the restricted path, exactly \
             as a real setuid mismatch would"
        );
    }

    /// `is_security_relevant_exec` itself can't be driven to a chosen value
    /// from a test (same as every other live privilege primitive in this
    /// codebase -- there is no way to make this test process itself actually
    /// setuid/setgid/capability-elevated), so this is a sanity check, not a
    /// behavioral one: calling the real platform primitive must not panic or
    /// otherwise misbehave, and on this (ordinary, unprivileged, not
    /// specially exec'd) test process it must report `false`. The dispatch
    /// logic itself -- that a `true` result actually routes to the
    /// restricted reader -- is exercised via the injectable
    /// `security_relevant` parameter in the test above instead.
    #[test]
    fn is_security_relevant_exec_runs_without_crashing_and_is_false_for_this_ordinary_test_process()
    {
        assert!(
            !is_security_relevant_exec(),
            "this test binary is an ordinary, unprivileged process -- neither setuid, setgid, \
             nor file-capability-elevated -- so the real platform primitive \
             (getauxval(AT_SECURE) on Linux, issetugid() on macOS/BSD) must report false for it"
        );
    }
}

