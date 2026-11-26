/*!
Streams nested anywhere in a value pup writes, sent without ever being materialized.

A `table_input_stream`/`binary_stream` that is the whole value being written has
always been sent incrementally (`StreamHeader{table|binary}`, then one frame per
row/chunk). This module generalizes that to a stream at *any* position: a struct
field, a list or dict element, a table cell, a cell of a row of another stream, at
any depth.

# Wire format

Where the value holds a stream, the serializer writes a `StreamRef` element
instead (a fresh `stream_id`, plus the stream's column types for a table stream),
and the struct/list/dict/table holding it refers to that element like to any
other. The stream itself is registered with the exchange's `StreamCollector`.
Once the value's own frame is fully written, each registered stream's data
follows out of band as `StreamFrame`s tagged with its id (`TableStreamFrame.nested`
inside a top-level table stream), ending with exactly one `end`/`error` frame per
stream. A row of a stream may itself hold streams: they are declared by that
row's frame, and their frames follow it.

# Writing: one pump per stream, one multiplexing writer

Every stream gets a *pump* thread that reads it and encodes each row/chunk into a
finished, length-delimited frame, handed over a small bounded channel to the one
thread that owns the destination, `run_mux`. Of the pumps with a frame ready, it
writes the one whose stream has had the fewest bytes written so far
(`next_frame`), blocking on all of them at once when none is ready. So no stream
with data can be starved by another, however fast or unbounded that other one
is, and nothing ever waits for one stream to *finish* before another is written.
When the transport is congested (the reader isn't taking frames as fast as they
are made) every pump has a frame waiting, and the destination is shared strictly
fairly by bytes.

A pump never writes to the destination itself, and a stream declared by a row is
only started (its pump spawned) by `run_mux` right after writing the frame that
declares it -- so the reader always sees a stream's declaration before any of its
frames, whatever order the pumps run in.

# Reading: a source reader and a demand-driven dispatcher

The reading side hands back live stream handles at once (the value is complete as
soon as its own frame is read), and two threads then feed them:

- `pup-stream-reader` owns the source: reads every frame, deserializes rows
  (creating the handles of any streams they declare), validates every stream id,
  and forwards everything, in wire order, to
- `pup-stream-demux` (`dispatch`), which hands each row/chunk to its stream's
  reader.

There is no channel back to the writer, so the writer can't be told to hold one
stream back while another is read. Multiplexing over one byte stream then forces a
choice when the frame at the head of the wire is for a stream nobody is reading:
block on it (and stall every other stream, possibly forever), or queue it. The
dispatcher queues it, but only takes frames off the wire when they're wanted:
each nested stream's channel is a rendezvous channel, so the dispatcher can see
whether a stream's reader is waiting right now, and it reads ahead only a small
prefetch (`PREFETCH_BYTES`) unless some reader is waiting for
a frame it doesn't have yet. Hence:

- a value nobody reads costs a bounded prefetch -- the writer is then held up by
  the transport, as with any pipe;
- a reader waiting on one stream is never blocked behind another stream that
  nobody reads; that one's frames are queued meanwhile, still encoded (compact:
  ~40 bytes for a `seq` row, decoded only once read) -- up to
  `MAX_QUEUED_BYTES_PER_STREAM` (64 MiB) per stream and `MAX_QUEUED_BYTES`
  (256 MiB) in all, which is the real memory bound. Note that *any* value whose
  streams are not read concurrently queues: reading a struct's fields one after
  the other, the later fields' data arrives (interleaved on the wire) while the
  earlier one is read. The writer is also work-conserving, so while the stream
  being read has a slow producer, an unread sibling with a fast one gets all the
  bandwidth (without the cap: gigabytes within seconds for an unread `$(yes)`).
  Past the cap the stream is *failed*: its reader, if it ever reads it, gets an
  error saying why, and the rest of its frames are discarded as they arrive. So
  a stream that isn't read while its siblings are fails once more than 64 MiB of
  it (encoded) has arrived meanwhile.
- the exit-status backstop of a response (`ResponseContext::finish_exchange`)
  drains the exchange: every remaining frame is taken off the wire, queued up to
  the same caps, so the peer can finish writing and exit.

A reader dropping a stream is noticed (its channel disconnects) and its frames
are discarded from then on -- the writer still sends them, it can't know.
*/

use crate::lang::data::binary::{BinaryReader, binary_channel_raw};
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::{CrushError, CrushResult, data_error, error};
use crate::lang::pipe::{StreamId, TableInputStream, rendezvous_streams};
use crate::lang::serialization::model::{self, Element, SerializedValue};
use crate::lang::serialization::{
    DeserializationState, PUP_STACK_SIZE, ResponseContext, Serializable, SerializationState,
    error_from_wire, new_deserialization_state, read_length_delimited, wire_error,
};
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;
use crossbeam::channel::{Receiver, Select, Sender, TrySendError, bounded};
use parking_lot::Mutex;
use prost::Message;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;

/// The most nested streams one exchange may have open (declared, not yet ended) at
/// any one time. Each costs the writer a thread and the reader a channel and queue;
/// both sides enforce it, the writer by refusing to write a value that would exceed
/// it, so honest writers never trip the reader's check -- see `Exchange::register`.
pub(crate) const MAX_OPEN_STREAMS: usize = 1024;

/// How many bytes, in total over all of an exchange's streams, the reading side
/// reads ahead of what their readers have asked for -- see `dispatch`.
pub(crate) const PREFETCH_BYTES: usize = 1 << 20;

/// The most the reading side queues for one nested stream that isn't being read,
/// while frames are taken off the transport to reach another stream's (or to
/// finish the exchange) -- and in total over all of an exchange's streams (the
/// largest queue is failed first). Counted as the rows/chunks came off the
/// transport -- queued still encoded, back to back in one buffer per stream, and
/// decoded only when read (see `Queue`) -- plus `ITEM_OVERHEAD` (a few dozen bytes)
/// per queued row, so these figures are the real memory bound, give or take
/// allocator slack. Past either, the stream is failed (its reader, if it ever reads
/// it, gets an error saying so) and the rest of it discarded as it arrives. Without
/// a channel back to the writer the alternative is unbounded memory -- e.g. an
/// unread `$(yes)` next to a slow stream being read.
///
/// When it triggers: whenever the streams of one value aren't read concurrently --
/// e.g. two struct fields read one after the other, the second's data arriving
/// meanwhile -- and the unread one's data exceeds this. As a guide (debug build,
/// measured): a `seq` row costs ~40 bytes queued, so ~1.6M such rows fit per
/// stream; a row of `files` a few hundred.
pub(crate) const MAX_QUEUED_BYTES_PER_STREAM: usize = 64 << 20;
pub(crate) const MAX_QUEUED_BYTES: usize = 256 << 20;

/// The reader-internal key of a top-level table stream routed through the
/// dispatcher. Never a wire id: those start at 1, see `Exchange`.
const TOP: u64 = 0;

// ---------------------------------------------------------------------------
// Writing side
// ---------------------------------------------------------------------------

/// A stream found in a value being written, still to be sent.
pub(crate) enum PendingStream {
    Table(Arc<TableInputStream>),
    Binary(Box<dyn BinaryReader + Send + Sync>),
}

/// State shared by every frame of one exchange (one value written by
/// `serialize_writer`, and every stream nested in it).
pub(crate) struct Exchange {
    /// The next wire stream id. Starts at 1: 0 is never a valid wire id.
    next_id: AtomicU64,
    /// Identities of every table stream registered so far -- see `register`.
    sent: Mutex<HashSet<StreamId>>,
    /// Streams registered whose terminal frame `run_mux` hasn't written yet.
    open: AtomicUsize,
}

impl Exchange {
    pub(crate) fn new() -> Arc<Exchange> {
        Arc::new(Exchange {
            next_id: AtomicU64::new(1),
            sent: Mutex::new(HashSet::new()),
            open: AtomicUsize::new(0),
        })
    }

    /// Allocates a wire id for a newly found stream.
    ///
    /// `MAX_OPEN_STREAMS` is checked against streams registered but whose terminal
    /// frame isn't written yet. The reader counts declarations and terminal frames
    /// in wire order; since a declaration is always written after its registration
    /// and a terminal frame is only uncounted here once actually written, the
    /// reader's count at any declaration never exceeds this one at some
    /// registration -- so a value this accepts, the reader accepts.
    fn register(&self, identity: Option<StreamId>) -> CrushResult<u64> {
        if let Some(identity) = identity {
            if !self.sent.lock().insert(identity) {
                return data_error(
                    "Can't send the same stream twice: pup sends a stream's rows only once, \
                     so one stream can't appear in two different rows of a stream being sent",
                );
            }
        }
        let open = self.open.fetch_add(1, Ordering::SeqCst) + 1;
        if open > MAX_OPEN_STREAMS {
            self.open.fetch_sub(1, Ordering::SeqCst);
            return data_error(format!(
                "Can't send more than {} nested streams open at once with pup",
                MAX_OPEN_STREAMS
            ));
        }
        Ok(self.next_id.fetch_add(1, Ordering::SeqCst))
    }

    /// Marks the top-level stream as sent, so that a row holding it is refused.
    pub(crate) fn reserve(&self, identity: StreamId) {
        self.sent.lock().insert(identity);
    }

    fn closed(&self, n: usize) {
        self.open.fetch_sub(n, Ordering::SeqCst);
    }
}

/// The writing side's per-frame stream bookkeeping, held in
/// `SerializationState::streams`. `None` there means streams can't be sent in the
/// value being written (`serialize_writer_sync` and friends, whose callers write
/// more after it on the same destination, or can't hand the destination to a
/// background thread).
pub(crate) struct StreamCollector {
    exchange: Arc<Exchange>,
    /// The element index of every table stream already written in this frame, so
    /// that a stream referred to twice is one stream on the other side too.
    local: HashMap<StreamId, usize>,
    /// Streams first written in this frame, in order, with their wire ids.
    pub(crate) declared: Vec<(u64, PendingStream)>,
}

impl StreamCollector {
    pub(crate) fn new(exchange: Arc<Exchange>) -> StreamCollector {
        StreamCollector { exchange, local: HashMap::new(), declared: Vec::new() }
    }

    /// Undoes this frame's registrations, for a frame that failed to serialize and
    /// so is never written.
    fn abandon(self) {
        self.exchange.closed(self.declared.len());
    }
}

/// Writes the `StreamRef` placeholder for a stream reached while serializing a
/// value, registering the stream to be sent after the frame -- see this module's
/// doc comment. Called by `Value::serialize` instead of draining the stream.
pub(crate) fn serialize_stream_ref(
    value: &Value,
    elements: &mut Vec<Element>,
    state: &mut SerializationState,
) -> CrushResult<usize> {
    let Some(collector) = state.streams.as_mut() else {
        return data_error(format!(
            "pup can't send a stream (`{}`) here: a stream can only be sent as (part of) a \
             value written on its own -- e.g. piped in as a closure's input, returned by \
             one, or written with `$pup.to` -- not inside a closure being sent, a native \
             command's arguments or its non-stream result",
            value.value_type()
        ));
    };
    let (identity, pending) = match value {
        Value::TableInputStream(s) => {
            if let Some(idx) = collector.local.get(&s.id()) {
                return Ok(*idx);
            }
            (Some(s.id()), PendingStream::Table(s.clone()))
        }
        // Clones of a binary reader sharing one cursor report one id (see
        // `BinaryReader::id`): sent as one stream, exactly like a table stream
        // referred to twice, never as two pumps racing for its bytes. (A reader
        // whose clones are independent copies reports a fresh id each time, and is
        // sent once per reference -- correctly, each copy whole.)
        Value::BinaryInputStream(b) => {
            if let Some(idx) = collector.local.get(&b.id()) {
                return Ok(*idx);
            }
            (Some(b.id()), PendingStream::Binary(b.as_ref().clone()))
        }
        _ => return error("Expected a stream"),
    };
    let stream_id = collector.exchange.register(identity)?;
    // From here on this frame owns the registration: if it fails, `abandon` it.
    collector.declared.push((stream_id, pending));
    let kind = match value {
        Value::TableInputStream(s) => {
            let mut column_types = Vec::new();
            for c in s.types() {
                column_types.push(c.serialize(elements, state)? as u64);
            }
            model::stream_ref::Kind::Table(model::TableType { column_types })
        }
        _ => model::stream_ref::Kind::Binary(true),
    };
    let idx = elements.len();
    elements.push(Element {
        element: Some(model::element::Element::StreamRef(model::StreamRef {
            stream_id,
            kind: Some(kind),
        })),
    });
    if let (Some(identity), Some(collector)) = (identity, state.streams.as_mut()) {
        collector.local.insert(identity, idx);
    }
    Ok(idx)
}

/// Serializes one row of a stream being sent into its frame body, collecting the
/// streams it declares. On failure the row's registrations are undone.
pub(crate) fn serialize_row(
    row: &Row,
    exchange: &Arc<Exchange>,
) -> CrushResult<(SerializedValue, Vec<(u64, PendingStream)>)> {
    let mut state = super::new_serialization_state(super::capture::discover(row.cells())?);
    state.streams = Some(StreamCollector::new(exchange.clone()));
    let mut elements = Vec::new();
    match row.serialize(&mut elements, &mut state) {
        Ok(root) => {
            let collector = state.streams.take().expect("set above");
            Ok((SerializedValue { root: root as u64, elements }, collector.declared))
        }
        Err(e) => {
            if let Some(collector) = state.streams.take() {
                collector.abandon();
            }
            Err(e)
        }
    }
}

/// What a pump hands `run_mux`: one finished frame (possibly empty: a top-level
/// stream's clean end is no frame at all when it declared no nested streams), the
/// streams it declares, and -- on the pump's last message only -- how it ended.
struct PumpMsg {
    bytes: Vec<u8>,
    declare: Vec<(u64, PendingStream)>,
    /// `Some` on the pump's terminal message.
    terminal: Option<CrushResult<()>>,
    /// Whether this is the terminal frame of a *nested* stream (counted in
    /// `Exchange::open`), as opposed to the top-level stream's.
    nested_terminal: bool,
}

/// How the frames of nested streams are wrapped, which depends on what the
/// exchange's top-level value is.
#[derive(Clone, Copy)]
pub(crate) enum Mode {
    /// The top-level value is an ordinary value: bare `StreamFrame`s.
    Value,
    /// The top-level value is a table stream: `TableStreamFrame{nested}`.
    TopTable,
}

fn encode_nested(mode: Mode, frame: model::StreamFrame) -> Vec<u8> {
    match mode {
        Mode::Value => frame.encode_length_delimited_to_vec(),
        Mode::TopTable => model::TableStreamFrame {
            body: Some(model::table_stream_frame::Body::Nested(frame)),
        }
        .encode_length_delimited_to_vec(),
    }
}

fn nested_frame(stream_id: u64, body: model::stream_frame::Body) -> model::StreamFrame {
    model::StreamFrame { stream_id, body: Some(body) }
}

/// Body of a nested stream's pump thread -- see this module's doc comment.
fn pump(stream_id: u64, stream: PendingStream, exchange: Arc<Exchange>, mode: Mode, tx: Sender<PumpMsg>) {
    let send = |bytes, declare, terminal: Option<CrushResult<()>>| {
        let nested_terminal = terminal.is_some();
        tx.send(PumpMsg { bytes, declare, terminal, nested_terminal }).is_ok()
    };
    let fail = |e: CrushError| {
        let frame = nested_frame(stream_id, model::stream_frame::Body::Error(wire_error(&e)));
        send(encode_nested(mode, frame), Vec::new(), Some(Err(e)));
    };
    match stream {
        PendingStream::Table(stream) => loop {
            let row = match stream.recv() {
                Ok(row) => row,
                Err(e) if e.is_disconnected() => {
                    let frame = nested_frame(stream_id, model::stream_frame::Body::End(true));
                    send(encode_nested(mode, frame), Vec::new(), Some(Ok(())));
                    return;
                }
                Err(e) => return fail(e),
            };
            match serialize_row(&row, &exchange) {
                Ok((sv, declare)) => {
                    let frame = nested_frame(stream_id, model::stream_frame::Body::Row(sv));
                    if !send(encode_nested(mode, frame), declare, None) {
                        return;
                    }
                }
                Err(e) => return fail(e),
            }
        },
        PendingStream::Binary(mut reader) => {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        let frame = nested_frame(stream_id, model::stream_frame::Body::End(true));
                        send(encode_nested(mode, frame), Vec::new(), Some(Ok(())));
                        return;
                    }
                    Ok(n) => {
                        let frame = nested_frame(stream_id, model::stream_frame::Body::Chunk(buf[..n].to_vec()));
                        if !send(encode_nested(mode, frame), Vec::new(), None) {
                            return;
                        }
                    }
                    // Converted first so a real `CrushError` smuggled through this
                    // `io::Error` keeps its error code, see `write_binary_stream`.
                    Err(e) => return fail(e.into()),
                }
            }
        }
    }
}

/// Body of a top-level table stream's pump (`Mode::TopTable`): the same frames
/// a top-level table stream was always written as, plus a `TableStreamFrame{end}` -- only if some
/// row declared a nested stream, so a stream without nested streams is written
/// exactly as before they existed.
fn top_pump(stream: Arc<TableInputStream>, exchange: Arc<Exchange>, tx: Sender<PumpMsg>) {
    let mut declared_any = false;
    let send = |bytes, declare, terminal| tx.send(PumpMsg { bytes, declare, terminal, nested_terminal: false }).is_ok();
    let fail = |e: CrushError| {
        let frame = model::TableStreamFrame {
            body: Some(model::table_stream_frame::Body::Error(wire_error(&e))),
        };
        send(frame.encode_length_delimited_to_vec(), Vec::new(), Some(Err(e)));
    };
    loop {
        let row = match stream.recv() {
            Ok(row) => row,
            Err(e) if e.is_disconnected() => {
                let bytes = if declared_any {
                    model::TableStreamFrame { body: Some(model::table_stream_frame::Body::End(true)) }
                        .encode_length_delimited_to_vec()
                } else {
                    Vec::new()
                };
                send(bytes, Vec::new(), Some(Ok(())));
                return;
            }
            Err(e) => return fail(e),
        };
        // The row as is, not `row.materialize()`d first: materializing would unshare
        // structs its cells share, and drain any stream in them.
        match serialize_row(&row, &exchange) {
            Ok((sv, declare)) => {
                declared_any |= !declare.is_empty();
                let frame = model::TableStreamFrame { body: Some(model::table_stream_frame::Body::Row(sv)) };
                if !send(frame.encode_length_delimited_to_vec(), declare, None) {
                    return;
                }
            }
            Err(e) => return fail(e),
        }
    }
}

fn spawn_pump(
    stream_id: u64,
    stream: PendingStream,
    exchange: &Arc<Exchange>,
    mode: Mode,
) -> CrushResult<Receiver<PumpMsg>> {
    let (tx, rx) = bounded(2);
    let exchange = exchange.clone();
    let builder = thread::Builder::new().name("pup-stream-pump".to_string());
    // A table stream's rows are serialized here, which recurses once per nesting
    // level, so needs the same stack as `on_pup_stack`; a binary one doesn't.
    let builder = match stream {
        PendingStream::Table(_) => builder.stack_size(PUP_STACK_SIZE),
        PendingStream::Binary(_) => builder,
    };
    builder.spawn(move || pump(stream_id, stream, exchange, mode, tx))?;
    Ok(rx)
}

/// One pump `run_mux` is reading from.
struct Active {
    rx: Receiver<PumpMsg>,
    is_top: bool,
    /// Bytes written for this stream so far -- see `next_frame`.
    sent: u64,
}

/// Picks the next frame to write: of the pumps with a frame ready, the one whose
/// stream has had the fewest bytes written so far -- so every stream with data
/// gets an equal share of the destination *in bytes*, not in frames (a binary
/// stream's 64 KiB chunk would otherwise count the same as a ten-byte row), and the
/// reading side, buffering streams nobody is reading yet, buffers each about as
/// many bytes as it delivers of the one being read. If none has a frame ready,
/// flushes `destination` (whatever was written so far shouldn't sit in a buffer
/// while waiting for more) and blocks on all of them at once. `None` for a pump
/// that disconnected.
fn next_frame(active: &[Active], destination: &mut dyn Write) -> std::io::Result<(usize, Option<PumpMsg>)> {
    let mut order: Vec<usize> = (0..active.len()).collect();
    order.sort_by_key(|&i| active[i].sent);
    for &i in &order {
        match active[i].rx.try_recv() {
            Ok(msg) => return Ok((i, Some(msg))),
            Err(crossbeam::channel::TryRecvError::Disconnected) => return Ok((i, None)),
            Err(crossbeam::channel::TryRecvError::Empty) => {}
        }
    }
    destination.flush()?;
    let mut sel = Select::new();
    for a in active {
        sel.recv(&a.rx);
    }
    let op = sel.select();
    let i = op.index();
    Ok((i, op.recv(&active[i].rx).ok()))
}

/// What `run_mux` sends, besides the nested streams in `initial`.
pub(crate) enum Top {
    /// The top-level value was an ordinary value, already written.
    None,
    /// The top-level value is this table stream; its header is already written.
    Table(Arc<TableInputStream>),
}

/// The multiplexing writer -- see this module's doc comment. Runs until every
/// stream has ended, the destination fails, or the reader goes away; returns the
/// first error any stream ended with (the top-level stream's, if it had one),
/// matching what a top-level stream's writer reported before nested streams existed.
///
/// The reader going away (`BrokenPipe`) isn't an error: a stream, possibly
/// unbounded, can only ever end early that way, and whatever the far side made of
/// it is its own process's result to report.
pub(crate) fn run_mux(
    mut destination: Box<dyn Write + Send>,
    exchange: Arc<Exchange>,
    mode: Mode,
    top: Top,
    initial: Vec<(u64, PendingStream)>,
) -> CrushResult<()> {
    let mut active: Vec<Active> = Vec::new();
    if let Top::Table(stream) = top {
        let (tx, rx) = bounded(2);
        let exchange = exchange.clone();
        thread::Builder::new()
            .name("pup-stream-pump".to_string())
            .stack_size(PUP_STACK_SIZE)
            .spawn(move || top_pump(stream, exchange, tx))?;
        active.push(Active { rx, is_top: true, sent: 0 });
    }
    for (id, stream) in initial {
        active.push(Active { rx: spawn_pump(id, stream, &exchange, mode)?, is_top: false, sent: 0 });
    }
    let mut result: CrushResult<()> = Ok(());
    let mut top_failed = false;
    while !active.is_empty() {
        let (i, msg) = match next_frame(&active, destination.as_mut()) {
            Ok(next) => next,
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return result,
            Err(e) => return Err(e.into()),
        };
        let is_top = active[i].is_top;
        let Some(msg) = msg else {
            // A pump that disconnects without a terminal message panicked.
            active.swap_remove(i);
            if result.is_ok() {
                result = error("pup: stream writer thread panicked");
            }
            continue;
        };
        if !msg.bytes.is_empty() {
            if let Err(e) = destination.write_all(&msg.bytes) {
                if e.kind() == ErrorKind::BrokenPipe {
                    return result;
                }
                return Err(e.into());
            }
            active[i].sent += msg.bytes.len() as u64;
        }
        if msg.nested_terminal {
            exchange.closed(1);
        }
        if !msg.declare.is_empty() {
            // A new stream starts level with the least-served one, rather than at 0
            // with a head start over every stream that has been running a while.
            let sent = active.iter().map(|a| a.sent).min().unwrap_or(0);
            for (id, stream) in msg.declare {
                active.push(Active { rx: spawn_pump(id, stream, &exchange, mode)?, is_top: false, sent });
            }
        }
        if let Some(end) = msg.terminal {
            if let Err(e) = end {
                if is_top || (result.is_ok() && !top_failed) {
                    top_failed |= is_top;
                    result = Err(e);
                }
            }
            // Still at `i`: new pumps were only pushed after it.
            active.swap_remove(i);
        }
    }
    match destination.flush() {
        Err(e) if e.kind() != ErrorKind::BrokenPipe => Err(e.into()),
        _ => result,
    }
}

// ---------------------------------------------------------------------------
// Reading side
// ---------------------------------------------------------------------------

/// Where a stream's channel's error goes, for its producer hook to report once
/// its reader reaches the end -- see `TableInputStream::with_producer`.
type ErrorSlot = Arc<Mutex<Option<CrushError>>>;

enum SinkTx {
    Table(Sender<Row>),
    Binary(Sender<Box<[u8]>>),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Table,
    Binary,
}

/// The reading side's per-frame stream bookkeeping, held in
/// `DeserializationState::streams` -- `None` there means the value being read can't
/// hold a stream (a value read with `deserialize_reader_sync`, a restricted
/// native request, ...), and a `StreamRef` in it is an error.
#[derive(Default)]
pub(crate) struct SinkCollector {
    /// Every stream id declared so far in this exchange.
    declared: HashSet<u64>,
    /// How many of them are still open, as of the start of this frame.
    open: usize,
    /// Streams first declared in this frame.
    new: Vec<(u64, Kind, SinkTx, ErrorSlot)>,
}

/// Reads a `StreamRef` element: creates the stream's channel, hands back its live
/// reading end, and keeps the sending end for the exchange's dispatcher.
pub(crate) fn deserialize_stream_ref(
    r: &model::StreamRef,
    elements: &[Element],
    state: &mut DeserializationState,
) -> CrushResult<Value> {
    let kind = match &r.kind {
        Some(model::stream_ref::Kind::Table(t)) => {
            let mut column_types = Vec::with_capacity(t.column_types.len());
            for c in &t.column_types {
                column_types.push(ColumnType::deserialize(*c as usize, elements, state)?);
            }
            Some(column_types)
        }
        Some(model::stream_ref::Kind::Binary(_)) => None,
        None => return data_error("Corrupt pup value: stream reference of unknown kind"),
    };
    let Some(collector) = state.streams.as_mut() else {
        return data_error("pup value holds a stream where none can be received");
    };
    if r.stream_id == TOP {
        return data_error("Corrupt pup value: stream id 0");
    }
    if collector.open + collector.new.len() >= MAX_OPEN_STREAMS {
        return data_error(format!(
            "pup value has more than {} nested streams open at once",
            MAX_OPEN_STREAMS
        ));
    }
    if !collector.declared.insert(r.stream_id) {
        return data_error(format!("Corrupt pup value: stream id {} declared twice", r.stream_id));
    }
    let slot: ErrorSlot = Arc::new(Mutex::new(None));
    let hook = {
        let slot = slot.clone();
        move || match slot.lock().take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    };
    match kind {
        Some(column_types) => {
            let (output, input) = rendezvous_streams(column_types)?;
            input.with_producer(hook);
            collector.new.push((r.stream_id, Kind::Table, SinkTx::Table(output.into_sender()), slot));
            Ok(Value::TableInputStream(Arc::new(input)))
        }
        None => {
            let (sender, mut reader) = binary_channel_raw();
            reader.set_producer(Box::new(hook));
            collector.new.push((r.stream_id, Kind::Binary, SinkTx::Binary(sender), slot));
            Ok(Value::BinaryInputStream(reader))
        }
    }
}

/// A stream's sink collector for a new exchange, for reading its top-level frame.
pub(crate) fn new_sink_collector() -> SinkCollector {
    SinkCollector::default()
}

/// Whether reading a frame with `collector` declared any stream.
pub(crate) fn declares_streams(collector: &SinkCollector) -> bool {
    !collector.new.is_empty()
}

/// What the source reader hands the dispatcher for one stream. A row is kept as
/// it came off the wire -- encoded, and compact -- until someone reads it, with the
/// ids of the streams it declares (see `SourceReader::scan`).
enum SinkItem {
    Row(Vec<u8>, Vec<u64>),
    Chunk(Vec<u8>),
    End,
    Error(CrushError),
}

enum DispatchMsg {
    /// A stream declared by a row still queued, encoded: its frames are queued
    /// until that row is decoded and its handle given to someone (`Attach`).
    Declare(u64),
    /// A stream whose handle exists: its reader is at the other end of `SinkTx`.
    Attach(u64, SinkTx, ErrorSlot),
    Item(u64, SinkItem),
    /// A row already decoded, for a stream just attached with nothing queued yet:
    /// the row that made a top-level stream switch to the dispatcher.
    First(u64, Row),
}

/// One queued item, its payload (if any) in `Queue::bytes`.
enum Meta {
    Row { len: usize, declares: bool },
    Chunk { len: usize },
    End,
    Error(Box<CrushError>),
}

/// What a queued item costs beyond its payload bytes, for the caps.
const ITEM_OVERHEAD: usize = std::mem::size_of::<Meta>();

/// A stream's queue: every payload back to back in one buffer, so that what it
/// costs is close to what was read off the wire -- see `MAX_QUEUED_BYTES_PER_STREAM`.
#[derive(Default)]
struct Queue {
    meta: VecDeque<Meta>,
    bytes: VecDeque<u8>,
    /// The declared ids of every queued row that declares any, in order.
    declares: VecDeque<Vec<u64>>,
    /// Payload bytes plus `ITEM_OVERHEAD` per item.
    cost: usize,
}

impl Queue {
    fn push(&mut self, item: SinkItem) {
        let meta = match item {
            SinkItem::Row(bytes, ids) => {
                let declares = !ids.is_empty();
                if declares {
                    self.declares.push_back(ids);
                }
                self.cost += bytes.len();
                let len = bytes.len();
                self.bytes.extend(bytes);
                Meta::Row { len, declares }
            }
            SinkItem::Chunk(bytes) => {
                self.cost += bytes.len();
                let len = bytes.len();
                self.bytes.extend(bytes);
                Meta::Chunk { len }
            }
            SinkItem::End => Meta::End,
            SinkItem::Error(e) => Meta::Error(Box::new(e)),
        };
        self.cost += ITEM_OVERHEAD;
        self.meta.push_back(meta);
    }

    fn pop(&mut self) -> Option<SinkItem> {
        let meta = self.meta.pop_front()?;
        self.cost -= ITEM_OVERHEAD;
        Some(match meta {
            Meta::Row { len, declares } => {
                self.cost -= len;
                let bytes: Vec<u8> = self.bytes.drain(..len).collect();
                let ids = if declares { self.declares.pop_front().unwrap_or_default() } else { Vec::new() };
                SinkItem::Row(bytes, ids)
            }
            Meta::Chunk { len } => {
                self.cost -= len;
                SinkItem::Chunk(self.bytes.drain(..len).collect())
            }
            Meta::End => SinkItem::End,
            Meta::Error(e) => SinkItem::Error(*e),
        })
    }

    fn is_empty(&self) -> bool {
        self.meta.is_empty()
    }

    /// Empties the queue, returning the ids of the streams its rows declared.
    fn clear(&mut self) -> Vec<u64> {
        let ids = self.declares.drain(..).flatten().collect();
        *self = Queue::default();
        ids
    }
}

/// A row or chunk taken off a stream's queue (and, for a row, decoded), that its
/// reader hasn't taken yet.
enum Ready {
    Row(Row),
    Chunk(Box<[u8]>),
}

enum SinkState {
    /// Declared by a row not decoded yet: no reader can exist yet.
    Waiting,
    Live { tx: SinkTx, slot: ErrorSlot },
    /// Failed while `Waiting` (see `Dispatcher::overflow`): the handle its row
    /// creates once decoded is failed with this at once.
    Failed(String),
}

/// One stream, as the dispatcher sees it.
struct Sink {
    state: SinkState,
    queue: Queue,
    front: Option<Ready>,
    /// What `front` cost when it was queued.
    front_cost: usize,
}

impl Sink {
    fn new(state: SinkState) -> Sink {
        Sink { state, queue: Queue::default(), front: None, front_cost: 0 }
    }

    fn cost(&self) -> usize {
        self.queue.cost + self.front_cost
    }

    fn has_work(&self) -> bool {
        self.front.is_some() || !self.queue.is_empty()
    }
}

/// Whether a send on `tx` would succeed right now. A nested stream's channel is a
/// rendezvous one (see `stream_mux::deserialize_stream_ref`), so for one of those
/// this says whether its reader is waiting for its next row/chunk right now; for
/// a top-level stream's (buffered) channel, whether it has room. Also true once
/// the reader is gone. May be spuriously true, which only costs a loop.
fn sink_ready(tx: &SinkTx) -> bool {
    let mut sel = Select::new();
    match tx {
        SinkTx::Table(t) => sel.send(t),
        SinkTx::Binary(b) => sel.send(b),
    };
    sel.try_ready().is_ok()
}

fn clone_tx(tx: &SinkTx) -> SinkTx {
    match tx {
        SinkTx::Table(t) => SinkTx::Table(t.clone()),
        SinkTx::Binary(b) => SinkTx::Binary(b.clone()),
    }
}

fn overflow_message() -> String {
    format!(
        "pup: dropped a nested stream: more of it arrived, while it wasn't being read, \
         than pup holds for an unread stream ({} MiB per stream, {} MiB in all, counted \
         as it came off the transport). Its data had to be read off the transport \
         anyway: to reach another stream's -- whenever the streams of one value aren't \
         read concurrently, e.g. one after another -- or to let the sender finish. Read \
         such streams concurrently, or send them separately.",
        MAX_QUEUED_BYTES_PER_STREAM >> 20,
        MAX_QUEUED_BYTES >> 20,
    )
}

/// The `pup-stream-demux` thread's state -- see `dispatch`.
struct Dispatcher {
    env: Scope,
    sinks: HashMap<u64, Sink>,
    /// The total of every sink's `cost`.
    queued: usize,
    source_done: bool,
    /// Set by `ResponseContext::finish_exchange`: take every frame off the wire,
    /// regardless of demand, so the exchange can finish -- see `ExchangeHandle`.
    draining: bool,
}

impl Dispatcher {
    /// Forgets stream `id`, returning the streams its queued rows declared.
    fn drop_sink(&mut self, id: u64) -> Vec<u64> {
        match self.sinks.remove(&id) {
            Some(mut sink) => {
                self.queued -= sink.cost();
                sink.queue.clear()
            }
            None => Vec::new(),
        }
    }

    /// Fails stream `id` with `e`, dropping everything queued for it (and every
    /// stream declared by its dropped rows).
    fn fail(&mut self, id: u64, e: CrushError) {
        let Some(sink) = self.sinks.get(&id) else { return };
        let waiting = !matches!(sink.state, SinkState::Live { .. });
        let message = e.message();
        if let SinkState::Live { slot, .. } = &sink.state {
            *slot.lock() = Some(e);
        }
        let declared = self.drop_sink(id);
        if waiting {
            // Kept, failed, for its row to find once decoded.
            self.sinks.insert(id, Sink::new(SinkState::Failed(message)));
        }
        self.abandon(declared);
    }

    /// Forgets streams declared by rows that were dropped undecoded: nobody can
    /// ever get a handle to them.
    fn abandon(&mut self, mut ids: Vec<u64>) {
        while let Some(id) = ids.pop() {
            ids.extend(self.drop_sink(id));
        }
    }

    /// Fails stream `id` because too much of it is queued -- see
    /// `MAX_QUEUED_BYTES_PER_STREAM`.
    fn overflow(&mut self, id: u64) {
        self.fail(id, data_error::<()>(overflow_message()).unwrap_err());
    }

    fn attach(&mut self, id: u64, tx: SinkTx, slot: ErrorSlot) {
        match self.sinks.get_mut(&id) {
            Some(sink) => match &sink.state {
                SinkState::Waiting => sink.state = SinkState::Live { tx, slot },
                SinkState::Failed(message) => {
                    *slot.lock() = Some(data_error::<()>(message.clone()).unwrap_err());
                    self.drop_sink(id);
                    return;
                }
                SinkState::Live { .. } => return,
            },
            None => {
                self.sinks.insert(id, Sink::new(SinkState::Live { tx, slot }));
            }
        }
        self.flush(id);
    }

    /// Decodes a row taken off a stream's queue, attaching the streams it declares.
    fn decode(&mut self, bytes: &[u8]) -> CrushResult<Row> {
        let sv = SerializedValue::decode(bytes)
            .map_err(|e| data_error::<()>(format!("Corrupt pup frame: {}", e)).unwrap_err())?;
        let mut state = new_deserialization_state(&self.env, sv.elements.len());
        state.streams = Some(SinkCollector::default());
        let row = Row::deserialize(sv.root as usize, &sv.elements, &mut state);
        let collector = state.streams.take().unwrap_or_default();
        let row = row?;
        for (id, _, tx, slot) in collector.new {
            self.attach(id, tx, slot);
        }
        Ok(row)
    }

    /// Hands stream `id`'s reader whatever it will take right now, without blocking.
    fn flush(&mut self, id: u64) {
        loop {
            let Some(sink) = self.sinks.get_mut(&id) else { return };
            if !matches!(sink.state, SinkState::Live { .. }) {
                return;
            }
            if sink.front.is_none() {
                let before = sink.queue.cost;
                let Some(item) = sink.queue.pop() else { return };
                let cost = before - sink.queue.cost;
                match item {
                    SinkItem::Row(bytes, ids) => {
                        sink.front_cost = cost;
                        match self.decode(&bytes) {
                            Ok(row) => {
                                if let Some(sink) = self.sinks.get_mut(&id) {
                                    sink.front = Some(Ready::Row(row));
                                }
                            }
                            Err(e) => {
                                self.abandon(ids);
                                self.fail(id, e);
                                return;
                            }
                        }
                        continue;
                    }
                    SinkItem::Chunk(bytes) => {
                        sink.front_cost = cost;
                        sink.front = Some(Ready::Chunk(bytes.into_boxed_slice()));
                    }
                    SinkItem::End => {
                        self.queued -= cost;
                        self.abandon(vec![id]);
                        return;
                    }
                    SinkItem::Error(e) => {
                        if let SinkState::Live { slot, .. } = &sink.state {
                            *slot.lock() = Some(e);
                        }
                        self.queued -= cost;
                        self.abandon(vec![id]);
                        return;
                    }
                }
            }
            let Some(sink) = self.sinks.get_mut(&id) else { return };
            let front = sink.front.take();
            let SinkState::Live { tx, .. } = &sink.state else { return };
            let outcome = match (tx, front) {
                (SinkTx::Table(tx), Some(Ready::Row(row))) => match tx.try_send(row) {
                    Ok(()) => Ok(()),
                    Err(TrySendError::Full(row)) => Err(Some(Ready::Row(row))),
                    Err(TrySendError::Disconnected(_)) => Err(None),
                },
                (SinkTx::Binary(tx), Some(Ready::Chunk(c))) => match tx.try_send(c) {
                    Ok(()) => Ok(()),
                    Err(TrySendError::Full(c)) => Err(Some(Ready::Chunk(c))),
                    Err(TrySendError::Disconnected(_)) => Err(None),
                },
                // Kinds are validated by the source reader: never happens.
                _ => Err(None),
            };
            match outcome {
                Ok(()) => {
                    let delivered = sink.front_cost;
                    sink.front_cost = 0;
                    self.queued -= delivered;
                }
                Err(Some(ready)) => {
                    sink.front = Some(ready);
                    return;
                }
                Err(None) => {
                    // The reader is gone: nothing more of this stream is wanted.
                    self.abandon(vec![id]);
                    return;
                }
            }
        }
    }

    /// Queues `item` for stream `id`, hands over what its reader will take now, and
    /// enforces the queue caps.
    fn push(&mut self, id: u64, item: SinkItem) {
        // Nobody will ever decode a row of a stream that is gone or failed, so
        // nobody can ever get a handle to the streams it declares: forget their
        // placeholders, or they'd queue all their data for nothing (they used to be
        // cleaned up implicitly, when rows were decoded on arrival and dropped).
        let wanted = self.sinks.get(&id).is_some_and(|s| !matches!(s.state, SinkState::Failed(_)));
        if !wanted {
            // A stream already ended, failed (overflowed, or failed while waiting),
            // abandoned, or dropped by its reader.
            if let SinkItem::Row(_, ids) = item {
                self.abandon(ids);
            }
            return;
        }
        let sink = self.sinks.get_mut(&id).expect("checked above");
        let before = sink.queue.cost;
        sink.queue.push(item);
        self.queued += sink.queue.cost - before;
        self.flush(id);
        if self.sinks.get(&id).is_some_and(|s| s.cost() > MAX_QUEUED_BYTES_PER_STREAM) {
            self.overflow(id);
        }
        while self.queued > MAX_QUEUED_BYTES {
            let Some(largest) = self.sinks.iter().max_by_key(|(_, s)| s.cost()).map(|(id, _)| *id) else {
                break;
            };
            self.overflow(largest);
        }
    }

    /// Whether some stream's reader is waiting with nothing queued for it.
    fn demand(&self) -> bool {
        self.sinks.values().any(|s| match &s.state {
            SinkState::Live { tx, .. } => !s.has_work() && sink_ready(tx),
            _ => false,
        })
    }
}

/// The `pup-stream-demux` thread's body -- see this module's doc comment.
///
/// Every row/chunk waits, encoded, in its stream's own queue until that stream's
/// reader asks for it (each nested stream's channel is a rendezvous one, so a send
/// succeeds only into a waiting reader's hands); a row is decoded only then (one
/// ahead, at most). Frames are taken off the wire -- from the source reader, which
/// reads them in wire order -- only while
///
/// - less than `PREFETCH_BYTES` is queued in total, or
/// - some stream's reader is waiting and nothing is queued for it: it needs
///   whatever frames precede its next one, or
/// - the exchange is being finished (`draining`, see `ExchangeHandle`).
///
/// So a value nobody reads costs a bounded prefetch; a reader waiting on one stream
/// is never blocked behind another stream nobody reads -- that one's frames are
/// queued meanwhile; and what is queued is capped (see `MAX_QUEUED_BYTES_PER_STREAM`):
/// past that, the stream is failed and its frames discarded, rather than growing
/// without bound.
fn dispatch(rx: Receiver<DispatchMsg>, drain: Receiver<()>, env: Scope) {
    let mut d = Dispatcher { env, sinks: HashMap::new(), queued: 0, source_done: false, draining: false };
    loop {
        if d.source_done && !d.sinks.values().any(|s| s.has_work() && matches!(s.state, SinkState::Live { .. })) {
            // Every stream still open lost its source thread without a terminal
            // frame -- which only a panic does.
            for sink in d.sinks.values_mut() {
                if let SinkState::Live { slot, .. } = &sink.state {
                    *slot.lock() = Some(error::<()>("pup: stream reader thread failed").unwrap_err());
                }
            }
            return;
        }
        let take = !d.source_done && (d.draining || d.queued < PREFETCH_BYTES || d.demand());
        // Wait for a frame (if one may be taken), for the reader of a stream with
        // something for it -- and, if no frame may be taken, for a reader turning up
        // on any other stream, which may change that. Clones, since `Select` borrows
        // what it waits on and `sinks` is changed once it's done.
        let txs: Vec<(u64, SinkTx)> = d
            .sinks
            .iter()
            .filter(|(_, s)| !take || s.has_work())
            .filter_map(|(id, s)| match &s.state {
                SinkState::Live { tx, .. } => Some((*id, clone_tx(tx))),
                _ => None,
            })
            .collect();
        let mut sel = Select::new();
        let msg_op = if take { Some(sel.recv(&rx)) } else { None };
        let drain_op = if !d.draining { Some(sel.recv(&drain)) } else { None };
        let first_tx = msg_op.iter().chain(drain_op.iter()).count();
        for (_, tx) in &txs {
            match tx {
                SinkTx::Table(t) => sel.send(t),
                SinkTx::Binary(b) => sel.send(b),
            };
        }
        if msg_op.is_none() && txs.is_empty() && drain_op.is_none() {
            return;
        }
        let i = sel.ready();
        if Some(i) == msg_op {
            match rx.try_recv() {
                Ok(DispatchMsg::Declare(id)) => {
                    d.sinks.insert(id, Sink::new(SinkState::Waiting));
                }
                Ok(DispatchMsg::Attach(id, tx, slot)) => d.attach(id, tx, slot),
                Ok(DispatchMsg::Item(id, item)) => d.push(id, item),
                Ok(DispatchMsg::First(id, row)) => {
                    if let Some(sink) = d.sinks.get_mut(&id) {
                        if sink.front.is_none() && sink.queue.is_empty() {
                            sink.front = Some(Ready::Row(row));
                        }
                    }
                    d.flush(id);
                }
                Err(crossbeam::channel::TryRecvError::Empty) => {}
                Err(crossbeam::channel::TryRecvError::Disconnected) => d.source_done = true,
            }
        } else if Some(i) == drain_op {
            if !matches!(drain.try_recv(), Err(crossbeam::channel::TryRecvError::Empty)) {
                d.draining = true;
            }
        } else if let Some((id, _)) = txs.get(i - first_tx) {
            // A reader is waiting (or gone): hand it its next row/chunk -- or, if
            // nothing is queued for it, the next round sees it as demand.
            d.flush(*id);
        }
    }
}

/// One exchange's reader, as registered with the `ResponseContext` of the response
/// it belongs to -- see `ResponseContext::finish_exchange`.
///
/// An exchange only ends once its writer has written every nested stream to its
/// end, and the writer (a child process, typically) can only do that as fast as
/// the reader takes frames off the transport -- which, by design, it does only as
/// fast as the streams are read (see `dispatch`). So "has the child exited yet"
/// (the exit-status backstop) can't be asked of a response whose nested streams
/// are still being sent without first making the exchange finish: `drain` (dropped
/// to signal) makes the dispatcher take every remaining frame off the wire,
/// queueing each stream's (up to the caps, past which a stream is failed), and
/// `done` disconnects once the reader thread has read the exchange to its end.
pub(crate) struct ExchangeHandle {
    drain: Sender<()>,
    done: Receiver<()>,
}

impl ExchangeHandle {
    /// Drains the exchange and blocks until it has been read to its end.
    pub(crate) fn finish(self) {
        drop(self.drain);
        let _ = self.done.recv();
    }
}

/// What the source reader reads frames off, and what it does with the top-level
/// table stream if there is one.
pub(crate) enum ReadMode {
    /// After an ordinary value: `StreamFrame`s until every stream has ended.
    Value,
    /// A top-level table stream: `TableStreamFrame`s.
    TopTable(TopTableReader),
}

/// The top-level table stream's half of the source reader, for `ReadMode::TopTable`.
pub(crate) struct TopTableReader {
    /// Where its rows go until a nested stream shows up -- directly, exactly as
    /// before nested streams existed. Then handed to the dispatcher (as `TOP`).
    pub(crate) output: Option<crate::lang::pipe::TableOutputStream>,
    /// Receives the top-level stream's own result once it's known -- read by the
    /// stream's producer hook.
    pub(crate) result: Sender<CrushResult<()>>,
    pub(crate) context: Option<ResponseContext>,
}

/// The source reader thread's state -- see this module's doc comment.
struct SourceReader {
    env: Scope,
    max_len: Option<usize>,
    /// Whether `StreamRef`s may appear at all (not in restricted mode).
    allow_streams: bool,
    declared: HashSet<u64>,
    open: HashMap<u64, Kind>,
    dispatch: Option<Sender<DispatchMsg>>,
    /// The dispatcher's drain signal, handed to it when it's started -- see
    /// `ExchangeHandle`.
    drain: Option<Receiver<()>>,
}

impl SourceReader {
    fn dispatcher(&mut self) -> CrushResult<&Sender<DispatchMsg>> {
        if self.dispatch.is_none() {
            let (tx, rx) = bounded(16);
            let drain = self.drain.take().unwrap_or_else(|| bounded(0).1);
            let env = self.env.clone();
            thread::Builder::new()
                .name("pup-stream-demux".to_string())
                // Decodes rows as they're handed over, so needs the same stack as
                // `on_pup_stack`.
                .stack_size(PUP_STACK_SIZE)
                .spawn(move || dispatch(rx, drain, env))?;
            self.dispatch = Some(tx);
        }
        Ok(self.dispatch.as_ref().unwrap())
    }

    fn send(&mut self, msg: DispatchMsg) -> CrushResult<()> {
        // The dispatcher only goes away by panicking.
        if self.dispatcher()?.send(msg).is_err() {
            return error("pup: stream dispatcher thread failed");
        }
        Ok(())
    }

    /// Registers the streams declared by one frame (already deserialized).
    fn declare(&mut self, collector: SinkCollector) -> CrushResult<()> {
        if self.allow_streams {
            self.declared = collector.declared;
        }
        for (id, kind, tx, slot) in collector.new {
            self.open.insert(id, kind);
            self.send(DispatchMsg::Attach(id, tx, slot))?;
        }
        Ok(())
    }

    /// Finds the streams an encoded row declares -- without decoding the rest of it,
    /// which waits, encoded, until someone reads the row (see `dispatch`) -- checks
    /// them as `deserialize_stream_ref` would, and declares them to the dispatcher.
    fn scan(&mut self, bytes: &[u8]) -> CrushResult<Vec<u64>> {
        let scan = model::SerializedValueScan::decode(bytes)
            .map_err(|e| data_error::<()>(format!("Corrupt pup frame: {}", e)).unwrap_err())?;
        let mut ids = Vec::new();
        for r in scan.elements.into_iter().filter_map(|e| e.stream_ref) {
            if !self.allow_streams {
                return data_error("pup value holds a stream where none can be received");
            }
            let kind = match r.kind {
                Some(model::stream_ref::Kind::Table(_)) => Kind::Table,
                Some(model::stream_ref::Kind::Binary(_)) => Kind::Binary,
                None => return data_error("Corrupt pup value: stream reference of unknown kind"),
            };
            if r.stream_id == TOP {
                return data_error("Corrupt pup value: stream id 0");
            }
            if self.open.len() >= MAX_OPEN_STREAMS {
                return data_error(format!(
                    "pup value has more than {} nested streams open at once",
                    MAX_OPEN_STREAMS
                ));
            }
            if !self.declared.insert(r.stream_id) {
                return data_error(format!("Corrupt pup value: stream id {} declared twice", r.stream_id));
            }
            self.open.insert(r.stream_id, kind);
            self.send(DispatchMsg::Declare(r.stream_id))?;
            ids.push(r.stream_id);
        }
        Ok(ids)
    }

    /// Deserializes one row of a stream, which may declare further streams.
    fn row(&mut self, sv: &SerializedValue) -> CrushResult<(Row, SinkCollector)> {
        let mut state = new_deserialization_state(&self.env, sv.elements.len());
        if self.allow_streams {
            state.streams = Some(SinkCollector {
                declared: std::mem::take(&mut self.declared),
                open: self.open.len(),
                new: Vec::new(),
            });
        }
        let res = Row::deserialize(sv.root as usize, &sv.elements, &mut state);
        let collector = state.streams.take().unwrap_or_default();
        match res {
            Ok(row) => Ok((row, collector)),
            Err(e) => {
                self.declared = collector.declared;
                Err(e)
            }
        }
    }

    /// Handles one frame of a nested stream. `Err` is fatal to the whole exchange.
    fn nested(&mut self, frame: model::StreamFrameRaw) -> CrushResult<()> {
        let id = frame.stream_id;
        let Some(kind) = self.open.get(&id).copied() else {
            return data_error(format!("Corrupt pup stream: frame for stream {}, which isn't open", id));
        };
        match frame.body {
            Some(model::stream_frame_raw::Body::Row(bytes)) => {
                if kind != Kind::Table {
                    return data_error("Corrupt pup stream: row frame for a binary stream");
                }
                let ids = self.scan(&bytes)?;
                self.send(DispatchMsg::Item(id, SinkItem::Row(bytes, ids)))
            }
            Some(model::stream_frame_raw::Body::Chunk(bytes)) => {
                if kind != Kind::Binary {
                    return data_error("Corrupt pup stream: chunk frame for a table stream");
                }
                self.send(DispatchMsg::Item(id, SinkItem::Chunk(bytes)))
            }
            Some(model::stream_frame_raw::Body::End(_)) => {
                self.open.remove(&id);
                self.send(DispatchMsg::Item(id, SinkItem::End))
            }
            Some(model::stream_frame_raw::Body::Error(e)) => {
                self.open.remove(&id);
                self.send(DispatchMsg::Item(id, SinkItem::Error(error_from_wire(e))))
            }
            None => data_error("Corrupt pup stream: empty stream frame"),
        }
    }

    /// Ends every stream still open with (a copy of) `e`.
    fn fail_all(&mut self, e: &CrushError) {
        let wire = wire_error(e);
        let ids: Vec<u64> = self.open.drain().map(|(id, _)| id).collect();
        for id in ids {
            let _ = self.send(DispatchMsg::Item(id, SinkItem::Error(error_from_wire(wire.clone()))));
        }
    }

    fn run_value(&mut self, source: &mut dyn Read) {
        while !self.open.is_empty() {
            let res = match read_length_delimited::<model::StreamFrameRaw>(source, self.max_len) {
                Ok(Some(frame)) => self.nested(frame),
                Ok(None) => data_error("Truncated pup stream: it ended while nested streams were still open"),
                Err(e) => Err(e),
            };
            if let Err(e) = res {
                return self.fail_all(&e);
            }
        }
    }

    fn run_top_table(&mut self, source: &mut dyn Read, mut top: TopTableReader) {
        let mut top_open = true;
        let mut structured = false;
        // Ends the top-level stream with `result`: publishes the result first (the
        // structured-error flag before that, see `ResponseContext::saw_structured_error`),
        // then disconnects its reader -- which is what runs the producer hook that
        // reads the result.
        let close_top = |this: &mut Self, top: &mut TopTableReader, result: CrushResult<()>, structured: bool| {
            if structured {
                if let Some(context) = &top.context {
                    context.mark_structured_error();
                }
            }
            let _ = top.result.send(result);
            match top.output.take() {
                Some(output) => drop(output),
                None => {
                    let _ = this.send(DispatchMsg::Item(TOP, SinkItem::End));
                }
            }
        };
        loop {
            if !top_open && self.open.is_empty() {
                return;
            }
            let frame = match read_length_delimited::<model::TableStreamFrameRaw>(source, self.max_len) {
                Ok(Some(frame)) => frame,
                Ok(None) => {
                    if top_open {
                        close_top(self, &mut top, Ok(()), false);
                    }
                    if !self.open.is_empty() {
                        let e = data_error::<()>("Truncated pup stream: it ended while nested streams were still open").unwrap_err();
                        self.fail_all(&e);
                    }
                    return;
                }
                Err(e) => {
                    self.fail_all(&e);
                    if top_open {
                        close_top(self, &mut top, Err(e), false);
                    }
                    return;
                }
            };
            let res: CrushResult<()> = match frame.body {
                Some(model::table_stream_frame_raw::Body::Row(bytes)) if top_open && top.output.is_none() => {
                    // Already routed through the dispatcher: queued encoded, like any
                    // nested stream's rows.
                    match self.scan(&bytes) {
                        Ok(ids) => self.send(DispatchMsg::Item(TOP, SinkItem::Row(bytes, ids))),
                        Err(e) => Err(e),
                    }
                }
                Some(model::table_stream_frame_raw::Body::Row(bytes)) if top_open => {
                    let sv = SerializedValue::decode(&bytes[..])
                        .map_err(|e| data_error::<()>(format!("Corrupt pup frame: {}", e)).unwrap_err());
                    match sv.and_then(|sv| self.row(&sv)) {
                        Err(e) => Err(e),
                        Ok((row, collector)) => {
                            let nested = declares_streams(&collector);
                            if nested && top.output.is_some() {
                                // From now on the top-level stream's rows go through the
                                // dispatcher too, so neither it nor any nested stream
                                // blocks the others.
                                let output = top.output.take().unwrap();
                                let slot: ErrorSlot = Arc::new(Mutex::new(None));
                                if let Err(e) = self.send(DispatchMsg::Attach(TOP, SinkTx::Table(output.into_sender()), slot)) {
                                    close_top(self, &mut top, Err(e), false);
                                    return;
                                }
                            }
                            match self.declare(collector) {
                                Err(e) => Err(e),
                                Ok(()) => match &top.output {
                                    Some(output) => {
                                        if output.send(row).is_err() {
                                            // Downstream stopped reading early (e.g.
                                            // `head`), and no nested stream exists to
                                            // keep reading for -- benign, as everywhere
                                            // else this pattern appears.
                                            close_top(self, &mut top, Ok(()), false);
                                            return;
                                        }
                                        Ok(())
                                    }
                                    // The row that made the switch, decoded already: the
                                    // first of the stream's in the dispatcher.
                                    None => self.send(DispatchMsg::First(TOP, row)),
                                },
                            }
                        }
                    }
                }
                Some(model::table_stream_frame_raw::Body::Log(log)) => {
                    if let Some(context) = &top.context {
                        context.log(log);
                    }
                    Ok(())
                }
                Some(model::table_stream_frame_raw::Body::Error(e)) if top_open => {
                    structured = true;
                    top_open = false;
                    let err = error_from_wire(e);
                    close_top(self, &mut top, Err(err), structured);
                    Ok(())
                }
                Some(model::table_stream_frame_raw::Body::End(_)) if top_open => {
                    top_open = false;
                    close_top(self, &mut top, Ok(()), false);
                    Ok(())
                }
                Some(model::table_stream_frame_raw::Body::Nested(frame)) => self.nested(frame),
                Some(_) => data_error("Corrupt pup stream: frame for a table stream that already ended"),
                None => data_error("Empty table stream frame"),
            };
            if let Err(e) = res {
                self.fail_all(&e);
                if top_open {
                    close_top(self, &mut top, Err(e), structured);
                }
                return;
            }
        }
    }
}

/// Starts reading the out-of-band part of an exchange off `source` -- every frame
/// after the one(s) already read synchronously -- on a `pup-stream-reader` thread.
/// `initial` is what reading those declared (none, for a top-level table stream
/// whose rows haven't been read yet).
///
/// With a `context`, the exchange is registered with it, see `ExchangeHandle`.
pub(crate) fn spawn_reader(
    mut source: Box<dyn Read + Send>,
    env: &Scope,
    max_len: Option<usize>,
    initial: SinkCollector,
    mode: ReadMode,
    context: Option<&ResponseContext>,
) -> CrushResult<thread::JoinHandle<()>> {
    let env = env.clone();
    let (drain_sender, drain) = bounded::<()>(0);
    let (done, done_receiver) = bounded::<()>(0);
    // Without a context nobody can ask for a drain: the sender lives as long as the
    // reader thread, so the dispatcher never sees it disconnect.
    let keep_drain_sender = match context {
        Some(context) => {
            context.register_exchange(ExchangeHandle { drain: drain_sender, done: done_receiver });
            None
        }
        None => Some(drain_sender),
    };
    Ok(thread::Builder::new()
        .name("pup-stream-reader".to_string())
        // Deserializes every row, so needs the same stack as `on_pup_stack`.
        .stack_size(PUP_STACK_SIZE)
        .spawn(move || {
            // Dropped when this thread ends, for any reason: what `finish_exchange`
            // waits for.
            let _done = done;
            let _keep_drain_sender = keep_drain_sender;
            let mut reader = SourceReader {
                env,
                max_len,
                allow_streams: max_len.is_none(),
                declared: HashSet::new(),
                open: HashMap::new(),
                dispatch: None,
                drain: Some(drain),
            };
            if let Err(e) = reader.declare(initial) {
                reader.fail_all(&e);
                return;
            }
            match mode {
                ReadMode::Value => reader.run_value(source.as_mut()),
                ReadMode::TopTable(top) => reader.run_top_table(source.as_mut(), top),
            }
        })?)
}

#[cfg(test)]
mod dispatcher_tests {
    use super::*;

    fn dispatcher() -> Dispatcher {
        Dispatcher { env: Scope::create_root(), sinks: HashMap::new(), queued: 0, source_done: false, draining: false }
    }

    fn row(len: usize, declares: Vec<u64>) -> SinkItem {
        // Never decoded by these tests: the bytes needn't be a real row.
        SinkItem::Row(vec![0u8; len], declares)
    }

    fn declare(d: &mut Dispatcher, id: u64) {
        d.sinks.insert(id, Sink::new(SinkState::Waiting));
    }

    #[test]
    fn a_queue_hands_back_what_it_was_given_and_costs_it() {
        let mut q = Queue::default();
        q.push(row(10, vec![7, 8]));
        q.push(SinkItem::Chunk(vec![1, 2, 3]));
        q.push(row(5, vec![]));
        q.push(SinkItem::End);
        assert_eq!(q.cost, 18 + 4 * ITEM_OVERHEAD);
        assert!(matches!(q.pop(), Some(SinkItem::Row(b, ids)) if b.len() == 10 && ids == vec![7, 8]));
        assert!(matches!(q.pop(), Some(SinkItem::Chunk(b)) if b == vec![1, 2, 3]));
        assert!(matches!(q.pop(), Some(SinkItem::Row(b, ids)) if b.len() == 5 && ids.is_empty()));
        assert!(matches!(q.pop(), Some(SinkItem::End)));
        assert!(q.pop().is_none());
        assert_eq!(q.cost, 0);
        q.push(row(3, vec![9]));
        assert_eq!(q.clear(), vec![9]);
        assert_eq!(q.cost, 0);
    }

    /// The leak review found: a row of a stream that's already gone (its reader
    /// stopped early, say) declares streams nobody can ever get a handle to.
    #[test]
    fn a_row_of_a_stream_that_is_gone_abandons_the_streams_it_declares() {
        let mut d = dispatcher();
        declare(&mut d, 2);
        d.push(2, row(100, vec![]));
        d.push(1, row(10, vec![2]));
        assert!(!d.sinks.contains_key(&2), "the declared stream's placeholder should be forgotten");
        assert_eq!(d.queued, 0, "and what it had queued with it");
    }

    #[test]
    fn a_row_of_a_failed_stream_abandons_the_streams_it_declares() {
        let mut d = dispatcher();
        declare(&mut d, 1);
        d.overflow(1);
        assert!(matches!(d.sinks[&1].state, SinkState::Failed(_)));
        declare(&mut d, 2);
        d.push(1, row(10, vec![2]));
        assert!(!d.sinks.contains_key(&2));
        assert!(matches!(d.sinks[&1].state, SinkState::Failed(_)), "the failed stream stays failed for its row to find");
    }

    #[test]
    fn abandoning_a_placeholder_abandons_what_its_queued_rows_declare() {
        let mut d = dispatcher();
        declare(&mut d, 2);
        declare(&mut d, 3);
        declare(&mut d, 4);
        d.push(2, row(10, vec![3]));
        d.push(3, row(10, vec![4]));
        d.push(4, row(10, vec![]));
        assert!(d.queued > 0);
        d.abandon(vec![2]);
        assert!(d.sinks.is_empty());
        assert_eq!(d.queued, 0);
    }

    /// A placeholder queued past the cap is failed; the handle its row creates
    /// later gets that failure at once.
    #[test]
    fn an_overflowing_placeholder_fails_the_handle_created_for_it_later() {
        let mut d = dispatcher();
        declare(&mut d, 1);
        declare(&mut d, 2);
        d.push(1, row(MAX_QUEUED_BYTES_PER_STREAM / 2, vec![2]));
        d.push(1, row(MAX_QUEUED_BYTES_PER_STREAM / 2, vec![]));
        assert!(matches!(d.sinks[&1].state, SinkState::Failed(_)));
        assert!(!d.sinks.contains_key(&2), "what its dropped rows declared is forgotten");
        assert_eq!(d.queued, 0);
        let (tx, _rx) = bounded::<Row>(0);
        let slot: ErrorSlot = Arc::new(Mutex::new(None));
        d.attach(1, SinkTx::Table(tx), slot.clone());
        assert!(!d.sinks.contains_key(&1));
        let e = slot.lock().take().expect("the handle should be failed");
        assert!(e.message().contains("dropped a nested stream"), "{}", e.message());
    }

    /// The total cap fails the largest queue, and leaked placeholders must not be
    /// what pushes a wanted stream over it -- they're gone, see above.
    #[test]
    fn the_total_cap_fails_the_largest_queue() {
        let mut d = dispatcher();
        let n = MAX_QUEUED_BYTES / MAX_QUEUED_BYTES_PER_STREAM + 1;
        for id in 1..=n as u64 {
            declare(&mut d, id);
            d.push(id, row(MAX_QUEUED_BYTES_PER_STREAM - 1024 - id as usize, vec![]));
        }
        assert!(d.queued <= MAX_QUEUED_BYTES);
        assert!(matches!(d.sinks[&1].state, SinkState::Failed(_)), "the largest queue should be failed first");
        assert!(matches!(d.sinks[&(n as u64)].state, SinkState::Waiting));
    }
}
