use arcstr::ArcStr;
use crate::lang::any_str::AnyStr;
use crate::lang::data::binary::{BinaryReader, binary_channel};
use crate::lang::data::dict::Dict;
use crate::lang::data::list::List;
use crate::lang::data::r#struct::Struct;
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::{CrushResult, data_error, error};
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
fn read_length_delimited<M: Message + Default>(src: &mut dyn Read) -> CrushResult<Option<M>> {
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
    deserialize_reader_boxed(Box::new(source), env)
}

fn deserialize_reader_boxed(mut source: Box<dyn Read + Send>, env: &Scope) -> CrushResult<Value> {
    let Some(header) = read_length_delimited::<model::StreamHeader>(source.as_mut())? else {
        return data_error("Empty pup stream");
    };
    match header.kind {
        Some(model::stream_header::Kind::Table(table_header)) => {
            read_table_stream(table_header, source, env)
        }
        Some(model::stream_header::Kind::Binary(_)) => read_binary_stream(source),
        Some(model::stream_header::Kind::Value(_)) | None => {
            deserialize_value_frame(source.as_mut(), env)
        }
    }
}

fn deserialize_value_frame(source: &mut dyn Read, env: &Scope) -> CrushResult<Value> {
    let Some(sv) = read_length_delimited::<SerializedValue>(source)? else {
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
    let Some(header) = read_length_delimited::<model::StreamHeader>(source)? else {
        return data_error("Empty pup stream");
    };
    match header.kind {
        Some(model::stream_header::Kind::Value(_)) | None => deserialize_value_frame(source, env),
        _ => data_error("Expected an ordinary (non-stream) value here"),
    }
}

fn read_table_stream(
    header: model::TableStreamHeader,
    mut source: Box<dyn Read + Send>,
    env: &Scope,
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
                let frame = match read_length_delimited::<model::TableStreamFrame>(source.as_mut()) {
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

fn read_binary_stream(mut source: Box<dyn Read + Send>) -> CrushResult<Value> {
    let (mut writer, mut reader) = binary_channel();
    let handle = thread::Builder::new()
        .name("pup-stream-reader".to_string())
        .spawn(move || -> CrushResult<()> {
            loop {
                let frame = match read_length_delimited::<model::BinaryStreamFrame>(source.as_mut()) {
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

