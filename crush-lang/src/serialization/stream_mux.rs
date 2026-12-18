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

# Credit: nothing is sent that wasn't asked for

Where the exchange has a way back from reader to writer (`Exchange::with_credit`
on the writing side, `spawn_reader`'s `control` on the reading side), every nested
stream is *pulled*: the reader asks for rows with `StreamControl{request_rows}`
messages, sent on the opposite pipe from the data, and the writer sends a stream's
rows only as far as it was asked. The reader asks for `INITIAL_CREDIT` (32) rows of
each stream as soon as it's declared, and `CREDIT_TOP_UP` (16) more each time the
stream's reader has read 16, so no more than 32 rows of any stream are ever in
flight or queued; one more is a protocol violation (`PushResult::Violation`). A
stream nobody can read any more -- its reader dropped it, or the row declaring it
was dropped undecoded -- is cancelled with `StreamControl{cancel}`; its pump then
drops the stream, releasing its producer, and ends it. The top-level stream isn't
credited: it is the only one, so the transport's own backpressure suffices. The
`credit` bookkeeping on both sides is `Credit`.

Without a way back -- `$pup.to`/`$pup.from` writing to or reading from a file, or
a bare `binary_stream` pipe, the only remaining uncredited callers (`do`,
`pup_inner`, and `$remote.exec` are all credited) -- the writer sends every
stream as fast as it's read, and nothing bounds how much of a stream that isn't
read while its sibling is gets queued -- see `dispatch`.

A credited pump that's blocked waiting for credit that will now never come --
because its peer disappeared, or because this side's own job was explicitly
torn down -- is released by `Credit::cancel_all`, called from the caller's own
disconnect/termination handling (not from this module itself, which has no way
to know when either has happened): without it, such a pump waits forever,
orphaning whatever process is running it.

# Writing: one pump per stream, one multiplexing writer

Every stream gets a *pump* thread that -- once it has credit for one, if credited
-- reads a row/chunk off it and encodes it into a finished, length-delimited
frame, handed over a small bounded channel to the one thread that owns the
destination, `run_mux`. Of the pumps with a frame ready, it writes the next one
round-robin (`next_frame`), blocking on all of them at once when none is ready. So
no stream with data (and credit) can be starved by another, and nothing ever waits
for one stream to *finish* before another is written.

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
- `pup-stream-demux` (`dispatch`, `Dispatcher`), which queues each row/chunk for
  its stream -- encoded, decoded only once read -- and hands it to the stream's
  reader when that reader asks for it (each nested stream's channel is a
  rendezvous one, so the dispatcher can see whether a stream's reader is waiting
  right now), and, credited, asks for more as rows are read.

Multiplexing over one byte stream means the frame at the head of the wire may be
for a stream nobody is reading; it is queued, so a reader waiting on one stream is
never blocked behind another. Credited, that queue holds at most what was asked
for. Uncredited, frames are only taken off the wire when wanted, so a value nobody
reads holds up its writer; but a stream that isn't read while a sibling is (e.g.
two struct fields read one after the other) is queued in full meanwhile.

Explicit job termination (`ResponseContext::finish_exchange`) ends the *reading*
side of an exchange unconditionally: every stream still open is cancelled
(`StreamControl{cancel}`, credited; a local-only abandonment otherwise), and the
source reader keeps taking frames off the wire -- discarding whatever arrives
for a cancelled stream, without decoding it -- until the peer has finished
writing and can exit. A stream read to completion before `finish_exchange` is
called is left alone; one that wasn't is not guaranteed to ever be readable
again. Not called on a response's own ordinary completion: by then the result
is already in the caller's hands, and there is no way to tell a nested stream
it's about to read from one it never will -- see
`ResponseContext::finish_exchange`'s own doc comment. `Credit::cancel_all` (see
above) is the *writing* side's own counterpart, wired into the same explicit-
termination (and peer-gone) callers -- `do`'s "sudo:relay", `pup_inner`'s wire-
`JobControl{terminate}` handling, `$remote.exec`'s `relay_remote_control` -- so
both halves of an exchange stop on the same trigger: one tells the peer to stop
sending what this side was reading, the other releases what this side was
itself blocked sending.

A reader dropping a stream is noticed (its channel disconnects) and its frames are
discarded from then on -- and, credited, the stream is cancelled at the writer.
*/

use crate::lang::data::binary::{BinaryReader, binary_channel_raw};
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::{CrushError, CrushResult, data_error, error};
use crate::lang::pipe::{StreamId, TableInputStream, rendezvous_streams};
use crate::lang::serialization::model::{self, Element, SerializedValue};
use crate::lang::serialization::{
    DeserializationState, PUP_STACK_SIZE, ResponseContext, Serializable, SerializationState,
    deserialize_root, error_from_wire, new_deserialization_state, read_length_delimited, wire_error,
    write_length_delimited,
};
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;
use crossbeam::channel::{Receiver, Select, Sender, TrySendError, bounded};
use parking_lot::{Condvar, Mutex};
use prost::Message;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread;

/// The most nested streams one exchange may have open (declared, not yet ended) at
/// any one time. Each costs the writer a thread and the reader a channel and queue;
/// both sides enforce it, the writer by refusing to write a value that would exceed
/// it, so honest writers never trip the reader's check -- see `Exchange::register`.
pub(crate) const MAX_OPEN_STREAMS: usize = 1024;

/// How many rows (chunks, for a binary stream) of a nested stream the reading side
/// asks for as soon as the stream is declared -- and so the most of it ever
/// outstanding (asked for, not yet read) at once: the reader only asks for
/// `CREDIT_TOP_UP` more each time its reader has read that many, so outstanding
/// credit oscillates between 16 and 32. Receiving more of a stream than was asked
/// for is a protocol violation, see `PushResult::Violation`.
pub(crate) const INITIAL_CREDIT: u64 = 32;

/// How many rows of a nested stream its reader reads before the reading side asks
/// for that many more -- see `INITIAL_CREDIT`.
pub(crate) const CREDIT_TOP_UP: u64 = 16;

/// The reader-internal key of a top-level table stream routed through the
/// dispatcher. Never a wire id: those start at 1, see `Exchange`.
const TOP: u64 = 0;

/// The three checks every newly-seen stream id must pass, shared by
/// `deserialize_stream_ref` and `SourceReader::scan` (each against its own notion of
/// "currently open" and its own `declared` set): not the reserved `TOP` id, not
/// pushing the open count past `MAX_OPEN_STREAMS`, and not a `declared` id seen
/// again.
fn check_new_stream_id(id: u64, open_count: usize, declared: &mut HashSet<u64>) -> CrushResult<()> {
    if id == TOP {
        return data_error("Corrupt pup value: stream id 0");
    }
    if open_count >= MAX_OPEN_STREAMS {
        return data_error(format!(
            "pup value has more than {} nested streams open at once",
            MAX_OPEN_STREAMS
        ));
    }
    if !declared.insert(id) {
        return data_error(format!("Corrupt pup value: stream id {} declared twice", id));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Credit
// ---------------------------------------------------------------------------

/// One stream's credit, see `Credit`.
#[derive(Default)]
struct CreditEntry {
    /// Rows ever granted.
    granted: u64,
    /// Rows ever sent (writing side) or received (reading side).
    used: u64,
    cancelled: bool,
}

/// Per-stream credit bookkeeping, the same on both sides of an exchange: how many
/// rows (chunks) of each stream were ever granted, how many were used, and whether
/// the stream was cancelled. Outstanding credit is `granted - used`.
///
/// - The writing side holds one per exchange (`Exchange::with_credit`), fed by the
///   `StreamControl` messages its peer sends (`grant_credit`/`cancel`); every
///   nested stream's pump `acquire`s one row of credit before reading each row.
/// - The reading side's `Dispatcher` holds one recording what it granted, and
///   counts every row received against it (`try_consume`), so a peer sending more
///   than it was granted is caught at once.
///
/// A stream is only tracked between `open` and `forget`: credit or a cancel for
/// any other id -- one that already ended, say -- is ignored.
#[derive(Default)]
pub(crate) struct Credit {
    entries: Mutex<HashMap<u64, CreditEntry>>,
    changed: Condvar,
    /// Set, once, by `cancel_all` -- never cleared. Closes a real race
    /// between "the peer is gone, or this side's own job is being
    /// explicitly torn down, so every *currently* open stream is cancelled"
    /// and "a stream is declared concurrently, just after that sweep ran,
    /// which would otherwise start out *not* cancelled and wait forever for
    /// credit that will now never come" -- confirmed as a real gap, not
    /// just a theoretical one, while testing `cancel_all`'s own termination
    /// callers: `open` consults this so a stream opened after termination
    /// was ever requested is cancelled from the moment it exists, with no
    /// window where it could wait on `acquire` uncancelled.
    terminated: AtomicBool,
}

impl Credit {
    pub(crate) fn new() -> Arc<Credit> {
        Arc::new(Credit::default())
    }

    /// Starts tracking stream `id`, with no credit -- already cancelled if
    /// `cancel_all` has ever run for this ledger (see `terminated`'s own doc
    /// comment).
    fn open(&self, id: u64) {
        let mut entries = self.entries.lock();
        let entry = entries.entry(id).or_default();
        if self.terminated.load(Ordering::SeqCst) {
            entry.cancelled = true;
        }
    }

    /// Stops tracking stream `id`, waking a pump waiting for its credit.
    fn forget(&self, id: u64) {
        self.entries.lock().remove(&id);
        self.changed.notify_all();
    }

    /// Adds `rows` rows of credit for stream `id` -- on the writing side, what an
    /// incoming `StreamControl{request_rows}` does.
    pub(crate) fn grant_credit(&self, id: u64, rows: u64) {
        if let Some(e) = self.entries.lock().get_mut(&id) {
            e.granted = e.granted.saturating_add(rows);
        }
        self.changed.notify_all();
    }

    /// Cancels stream `id` -- on the writing side, what an incoming
    /// `StreamControl{cancel}` does: its pump stops waiting for credit, drops the
    /// stream and ends it. Used in production via `CreditSink::apply`.
    pub(crate) fn cancel(&self, id: u64) {
        if let Some(e) = self.entries.lock().get_mut(&id) {
            e.cancelled = true;
        }
        self.changed.notify_all();
    }

    /// Cancels every stream: for when the exchange is over -- its writer stopped,
    /// or the peer is gone -- so that no pump waits for credit that will never come.
    /// Also marks this ledger `terminated` (see that field's own doc comment), so
    /// a stream declared *after* this call is cancelled immediately too, not just
    /// the ones already open right now.
    pub(crate) fn cancel_all(&self) {
        self.terminated.store(true, Ordering::SeqCst);
        for e in self.entries.lock().values_mut() {
            e.cancelled = true;
        }
        self.changed.notify_all();
    }

    fn is_cancelled(&self, id: u64) -> bool {
        self.entries.lock().get(&id).is_none_or(|e| e.cancelled)
    }

    /// Granted but not yet used credit for stream `id`, if it's tracked.
    #[cfg_attr(not(test), allow(dead_code))] // Not used outside tests yet.
    pub(crate) fn outstanding(&self, id: u64) -> Option<u64> {
        self.entries.lock().get(&id).map(|e| e.granted - e.used)
    }

    /// Takes one row of credit for stream `id`, waiting for it if there is none.
    /// False if the stream is cancelled (or no longer tracked) instead.
    fn acquire(&self, id: u64) -> bool {
        let mut entries = self.entries.lock();
        loop {
            match entries.get_mut(&id) {
                None => return false,
                Some(e) if e.cancelled => return false,
                Some(e) if e.used < e.granted => {
                    e.used += 1;
                    return true;
                }
                Some(_) => self.changed.wait(&mut entries),
            }
        }
    }

    /// Takes one row of credit for stream `id` if there is one, without waiting.
    #[cfg(test)]
    fn try_acquire(&self, id: u64) -> bool {
        match self.entries.lock().get_mut(&id) {
            Some(e) if !e.cancelled && e.used < e.granted => {
                e.used += 1;
                true
            }
            _ => false,
        }
    }

    /// Counts one row received for stream `id` against its credit: `None` if the
    /// stream isn't tracked, else whether there was credit for it. Never waits.
    fn try_consume(&self, id: u64) -> Option<bool> {
        let mut entries = self.entries.lock();
        let e = entries.get_mut(&id)?;
        if e.used < e.granted {
            e.used += 1;
            Some(true)
        } else {
            Some(false)
        }
    }
}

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
    /// The credit the peer has granted for each nested stream -- `None` when there
    /// is no peer to ask (yet), and every stream is sent as fast as it's read.
    credit: Option<Arc<Credit>>,
}

impl Exchange {
    /// An exchange whose nested streams are sent without waiting for credit: for a
    /// destination with nobody on the other end to grant it.
    pub(crate) fn new() -> Arc<Exchange> {
        Exchange::build(None)
    }

    /// An exchange whose nested streams are only ever sent as far as `credit` --
    /// fed by the `StreamControl` messages the reading side sends back -- allows:
    /// each stream's pump waits for credit before reading each row, and stops (ending
    /// the stream) once the stream is cancelled. Used in production by
    /// `begin_long_lived_write` (`do`'s/`$remote.exec`'s/`pup_inner`'s own
    /// credited write side), not just by this module's own tests.
    pub(crate) fn with_credit(credit: Arc<Credit>) -> Arc<Exchange> {
        Exchange::build(Some(credit))
    }

    fn build(credit: Option<Arc<Credit>>) -> Arc<Exchange> {
        Arc::new(Exchange {
            next_id: AtomicU64::new(1),
            sent: Mutex::new(HashSet::new()),
            open: AtomicUsize::new(0),
            credit,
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
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        // Tracked from before its declaration is written, so no credit the peer
        // sends for it can arrive before.
        if let Some(credit) = &self.credit {
            credit.open(id);
        }
        Ok(id)
    }

    /// Marks the top-level stream as sent, so that a row holding it is refused.
    pub(crate) fn reserve(&self, identity: StreamId) {
        self.sent.lock().insert(identity);
    }

    fn closed(&self, n: usize) {
        self.open.fetch_sub(n, Ordering::SeqCst);
    }

    /// Forgets the credit of stream `id`, whose pump is done.
    fn forget(&self, id: u64) {
        if let Some(credit) = &self.credit {
            credit.forget(id);
        }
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
        for (id, _) in &self.declared {
            self.exchange.forget(*id);
        }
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
            value.value_type().brief()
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
///
/// With credit (`Exchange::with_credit`), every row/chunk is only read off the
/// stream once the peer has granted credit for it, so nothing is ever sent unasked;
/// once the stream is cancelled the pump drops it -- releasing its producer -- and
/// ends it with an `end` frame, so both sides stop counting it as open. (A cancel
/// arriving while the pump is blocked in the stream's own `recv` is acted on as soon
/// as that returns.)
fn pump(stream_id: u64, stream: PendingStream, exchange: Arc<Exchange>, mode: Mode, tx: Sender<PumpMsg>) {
    /// Forgets the stream's credit however the pump ends.
    struct Forget<'a>(&'a Exchange, u64);
    impl Drop for Forget<'_> {
        fn drop(&mut self) {
            self.0.forget(self.1);
        }
    }
    let _forget = Forget(&exchange, stream_id);
    let credit = exchange.credit.as_deref();
    // Waits for one row of credit; false once the stream is cancelled.
    let granted = || credit.is_none_or(|c| c.acquire(stream_id));
    let cancelled = || credit.is_some_and(|c| c.is_cancelled(stream_id));
    let send = |bytes, declare, terminal: Option<CrushResult<()>>| {
        let nested_terminal = terminal.is_some();
        tx.send(PumpMsg { bytes, declare, terminal, nested_terminal }).is_ok()
    };
    let end = || {
        let frame = nested_frame(stream_id, model::stream_frame::Body::End(true));
        send(encode_nested(mode, frame), Vec::new(), Some(Ok(())));
    };
    let fail = |e: CrushError| {
        let frame = nested_frame(stream_id, model::stream_frame::Body::Error(wire_error(&e)));
        send(encode_nested(mode, frame), Vec::new(), Some(Err(e)));
    };
    match stream {
        PendingStream::Table(stream) => loop {
            if !granted() {
                drop(stream);
                return end();
            }
            let row = match stream.recv() {
                Ok(row) => row,
                Err(e) if e.is_disconnected() => return end(),
                Err(e) => return fail(e),
            };
            if cancelled() {
                drop(row);
                drop(stream);
                return end();
            }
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
                if !granted() {
                    drop(reader);
                    return end();
                }
                match reader.read(&mut buf) {
                    Ok(0) => return end(),
                    Ok(_) if cancelled() => {
                        drop(reader);
                        return end();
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
}

/// What `next_frame` picked: either one of `active`'s own pumps (as before --
/// `None` once it's disconnected), or a frame off `run_mux`'s own `extra`
/// channel (see that function's own doc comment) -- already fully encoded,
/// to be written to the destination verbatim; `None` once `extra` itself has
/// disconnected (nothing more will ever come from it).
enum Picked {
    Pump(usize, Option<PumpMsg>),
    Extra(Option<Vec<u8>>),
}

/// Picks the next frame to write: the first pump with a frame ready, starting
/// from `start` and going round -- so of several pumps with credit (and data) none
/// is starved -- then, if none has one, `extra` (see `run_mux`'s own doc comment).
/// (No pump ever has a frame without having been asked for it, so there's no
/// congestion to share out beyond that.) If nothing is ready at all, flushes
/// `destination` (whatever was written so far shouldn't sit in a buffer while
/// waiting for more) and blocks on everything at once.
fn next_frame(
    active: &[Active],
    start: usize,
    extra: Option<&Receiver<Vec<u8>>>,
    destination: &mut dyn Write,
) -> std::io::Result<Picked> {
    for k in 0..active.len() {
        let i = (start + k) % active.len();
        match active[i].rx.try_recv() {
            Ok(msg) => return Ok(Picked::Pump(i, Some(msg))),
            Err(crossbeam::channel::TryRecvError::Disconnected) => return Ok(Picked::Pump(i, None)),
            Err(crossbeam::channel::TryRecvError::Empty) => {}
        }
    }
    if let Some(extra) = extra {
        match extra.try_recv() {
            Ok(bytes) => return Ok(Picked::Extra(Some(bytes))),
            Err(crossbeam::channel::TryRecvError::Disconnected) => return Ok(Picked::Extra(None)),
            Err(crossbeam::channel::TryRecvError::Empty) => {}
        }
    }
    destination.flush()?;
    let mut sel = Select::new();
    for a in active {
        sel.recv(&a.rx);
    }
    if let Some(extra) = extra {
        sel.recv(extra);
    }
    let op = sel.select();
    let i = op.index();
    if i < active.len() {
        Ok(Picked::Pump(i, op.recv(&active[i].rx).ok()))
    } else {
        Ok(Picked::Extra(op.recv(extra.expect("selected")).ok()))
    }
}

/// Wraps `bytes` (an already fully-encoded frame) as a `PupFrame{data}` frame
/// and writes it -- see `PupFrame`'s own doc comment in crush.proto. Used by
/// `run_mux` for every frame it writes when `tag` is set, and by whoever
/// writes a `do`/`$remote.exec` exchange's own initial frame(s) (built,
/// unwrapped, into an in-memory buffer first) before `run_mux` ever starts.
pub(crate) fn write_tagged(destination: &mut dyn Write, bytes: &[u8]) -> CrushResult<()> {
    let frame = model::PupFrame {
        body: Some(model::pup_frame::Body::Data(bytes.to_vec())),
    };
    write_length_delimited(destination, &frame)
}

/// What `run_mux` sends, besides the nested streams in `initial`.
pub(crate) enum Top {
    /// The top-level value was an ordinary value, already written.
    None,
    /// The top-level value is this table stream; its header is already written.
    Table(Arc<TableInputStream>),
}

/// Runs `write`, treating a destination write that failed only because the reader
/// went away (`BrokenPipe`) as "stop here, not an error" rather than a hard failure
/// -- shared by every write attempt in `run_mux`'s main loop (see that function's own
/// doc comment for why `BrokenPipe` specifically isn't an error). Returns `Ok(None)`
/// for that case, `Ok(Some(()))` on an ordinary successful write, and any other error
/// unchanged.
fn write_or_broken_pipe(write: impl FnOnce() -> CrushResult<()>) -> CrushResult<Option<()>> {
    match write() {
        Ok(()) => Ok(Some(())),
        Err(e) if e.is_broken_pipe() => Ok(None),
        Err(e) => Err(e),
    }
}

/// The multiplexing writer -- see this module's doc comment. Runs until every
/// stream has ended, the destination fails, or the reader goes away; returns the
/// first error any stream ended with (the top-level stream's, if it had one),
/// matching what a top-level stream's writer reported before nested streams existed.
///
/// The reader going away (`BrokenPipe`) isn't an error: a stream, possibly
/// unbounded, can only ever end early that way, and whatever the far side made of
/// it is its own process's result to report.
///
/// `tag`, when set, wraps every frame this writes (not `extra`'s own bytes,
/// already fully formed -- see below) as a `PupFrame{data}` frame instead of
/// writing it raw -- for a `do`/`$remote.exec` exchange's own pipe, so a
/// `StreamControl`/`JobControl` frame for the exchange's *other* direction
/// can be told apart from this value's own framing (see `write_tagged`).
///
/// `extra`, when given, is interleaved with the pumps' own frames exactly
/// like one more of them, except its bytes are written verbatim (never
/// wrapped by `tag`: they're already a complete, final frame -- the
/// caller's own `StreamControl`/`JobControl` traffic for the exchange's
/// *other* direction) and its presence alone keeps this loop running even
/// once every real pump has finished (`active` empty) -- precisely so a
/// `do`/`$remote.exec` exchange's control traffic keeps flowing for the
/// whole connection's life, not just while this value's own nested streams
/// are still open. Ends only once `extra` itself disconnects (and, by then,
/// `active` is empty too) or the destination fails.
pub(crate) fn run_mux(
    mut destination: Box<dyn Write + Send>,
    exchange: Arc<Exchange>,
    mode: Mode,
    top: Top,
    initial: Vec<(u64, PendingStream)>,
    tag: bool,
    mut extra: Option<Receiver<Vec<u8>>>,
) -> CrushResult<()> {
    /// However `run_mux` ends, no pump may be left waiting for credit: it would
    /// never notice nobody is taking its frames any more.
    struct CancelAll(Option<Arc<Credit>>);
    impl Drop for CancelAll {
        fn drop(&mut self) {
            if let Some(credit) = &self.0 {
                credit.cancel_all();
            }
        }
    }
    let _cancel_all = CancelAll(exchange.credit.clone());
    let mut active: Vec<Active> = Vec::new();
    if let Top::Table(stream) = top {
        let (tx, rx) = bounded(2);
        let exchange = exchange.clone();
        thread::Builder::new()
            .name("pup-stream-pump".to_string())
            .stack_size(PUP_STACK_SIZE)
            .spawn(move || top_pump(stream, exchange, tx))?;
        active.push(Active { rx, is_top: true });
    }
    for (id, stream) in initial {
        active.push(Active { rx: spawn_pump(id, stream, &exchange, mode)?, is_top: false });
    }
    let mut result: CrushResult<()> = Ok(());
    let mut top_failed = false;
    let mut next = 0;
    while !active.is_empty() || extra.is_some() {
        let picked = match next_frame(&active, next, extra.as_ref(), destination.as_mut()) {
            Ok(picked) => picked,
            Err(e) if e.kind() == ErrorKind::BrokenPipe => return result,
            Err(e) => return Err(e.into()),
        };
        let (i, msg) = match picked {
            Picked::Extra(Some(bytes)) => {
                if write_or_broken_pipe(|| destination.write_all(&bytes).map_err(Into::into))?.is_none() {
                    return result;
                }
                continue;
            }
            // Nothing more will ever arrive on `extra`: stop selecting on it,
            // and keep going on whatever real pumps (if any) are still open.
            Picked::Extra(None) => {
                extra = None;
                continue;
            }
            Picked::Pump(i, msg) => (i, msg),
        };
        let is_top = active[i].is_top;
        next = i + 1;
        let Some(msg) = msg else {
            // A pump that disconnects without a terminal message panicked.
            active.swap_remove(i);
            if result.is_ok() {
                result = error("pup: stream writer thread panicked");
            }
            continue;
        };
        if !msg.bytes.is_empty() {
            let wrote = if tag {
                write_or_broken_pipe(|| write_tagged(destination.as_mut(), &msg.bytes))?
            } else {
                write_or_broken_pipe(|| destination.write_all(&msg.bytes).map_err(Into::into))?
            };
            if wrote.is_none() {
                return result;
            }
        }
        if msg.nested_terminal {
            exchange.closed(1);
        }
        for (id, stream) in msg.declare {
            active.push(Active { rx: spawn_pump(id, stream, &exchange, mode)?, is_top: false });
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

/// Shared between `SourceReader` and the `dispatch` thread it starts: the specific
/// error that ended the dispatcher -- today only a credit violation (see
/// `Dispatcher::violation`) -- set just before the dispatcher drops its message
/// channel, so `SourceReader::send`'s next (necessarily failing) send can report
/// this exact error instead of a generic "the dispatcher thread failed", and so the
/// reader loop tears down (`fail_all`) with it at once instead of retrying or
/// reading further.
type FatalSlot = Arc<Mutex<Option<CrushError>>>;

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
    check_new_stream_id(r.stream_id, collector.open + collector.new.len(), &mut collector.declared)?;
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
pub(crate) enum SinkItem {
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

/// Whether `Dispatcher::push` accepted an item -- see `PushResult::Violation`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PushResult {
    /// Queued (or, for a stream that's gone, discarded).
    Accepted,
    /// A row/chunk of a credited stream that no credit was granted for: the peer
    /// sent more than was ever asked for (more than `INITIAL_CREDIT` outstanding).
    /// Fatal to the whole exchange, not just this stream: the item was not queued.
    Violation,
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
    /// Failed while `Waiting` (see `Dispatcher::fail`): the handle its row
    /// creates once decoded is failed with this at once.
    Failed(String),
}

/// One stream, as the dispatcher sees it.
struct Sink {
    state: SinkState,
    /// What arrived for the stream that its reader hasn't taken yet, rows still
    /// encoded. For a credited stream, never more than `INITIAL_CREDIT` rows.
    queue: VecDeque<SinkItem>,
    front: Option<Ready>,
    /// Rows/chunks handed to the reader since credit was last topped up.
    delivered: u64,
    /// Whether the stream's terminal frame (`end`/`error`) has arrived: once it has,
    /// there is nothing left to grant credit for or cancel at the peer.
    ended: bool,
}

impl Sink {
    fn new(state: SinkState) -> Sink {
        Sink { state, queue: VecDeque::new(), front: None, delivered: 0, ended: false }
    }

    fn has_work(&self) -> bool {
        self.front.is_some() || !self.queue.is_empty()
    }

    /// Empties the queue, returning the ids of the streams its rows declared.
    fn clear(&mut self) -> Vec<u64> {
        self.front = None;
        self.queue
            .drain(..)
            .flat_map(|item| match item {
                SinkItem::Row(_, ids) => ids,
                _ => Vec::new(),
            })
            .collect()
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

fn cancelled_message() -> String {
    "pup: a nested stream was cancelled before it was read to its end".to_string()
}

/// The `pup-stream-demux` thread's state -- see `dispatch`.
///
/// Credited (`control` is `Some`) when the exchange has a channel back to its
/// writer: then the dispatcher asks for every nested stream's rows itself --
/// `INITIAL_CREDIT` as soon as the stream is declared, `CREDIT_TOP_UP` more each
/// time its reader has read that many -- by sending `StreamControl` messages on
/// `control` (whoever holds the other end writes them to the peer), cancels every
/// stream nobody can read any more, and refuses (`PushResult::Violation`) any row
/// it didn't ask for. Uncredited, it asks for and enforces nothing, and the writer
/// must not wait for credit (`Exchange::new`).
pub(crate) struct Dispatcher {
    env: Scope,
    sinks: HashMap<u64, Sink>,
    /// What was granted for, and received of, each stream -- see `Credit`.
    credit: Arc<Credit>,
    control: Option<Sender<model::StreamControl>>,
    /// Cancels requested with `cancel`, applied by the dispatcher's own thread.
    cancels: (Sender<u64>, Receiver<u64>),
    source_done: bool,
    /// Set by `ResponseContext::finish_exchange`, once: every stream open at that
    /// moment is cancelled right away (`cancel_open`), and every stream declared or
    /// attached afterward is cancelled the instant it is (see `declared`) -- so the
    /// exchange is abandoned as a whole, not just as of one snapshot. Frames are
    /// still taken off the wire regardless of demand (see `take`, below) so the
    /// source reader notices the peer's `end`/`error` frames and `source_done`
    /// eventually becomes true -- see `ExchangeHandle`. Meant to be driven by
    /// explicit job termination, not ordinary completion -- see
    /// `ResponseContext::finish_exchange`'s own doc comment.
    finishing: bool,
}

impl Dispatcher {
    fn new(env: Scope, control: Option<Sender<model::StreamControl>>) -> Dispatcher {
        Dispatcher {
            env,
            sinks: HashMap::new(),
            credit: Credit::new(),
            control,
            cancels: crossbeam::channel::unbounded(),
            source_done: false,
            finishing: false,
        }
    }

    fn credited(&self) -> bool {
        self.control.is_some()
    }

    fn emit(&self, stream_id: u64, action: model::stream_control::Action) {
        if let Some(control) = &self.control {
            // Whoever reads these going away ends the exchange anyway.
            let _ = control.send(model::StreamControl { stream_id, action: Some(action) });
        }
    }

    /// Grants the peer `rows` more rows of stream `id`: records them, so that as
    /// many more rows of it are accepted (see `push`), and -- credited -- asks the
    /// peer for them with a `StreamControl{request_rows}`. Ignored for a stream that
    /// is gone, failed or already ended, and for the top-level stream, which isn't
    /// credited.
    pub(crate) fn grant_credit(&self, id: u64, rows: u64) {
        if id == TOP || !self.sinks.get(&id).is_some_and(|s| !s.ended && !matches!(s.state, SinkState::Failed(_))) {
            return;
        }
        self.credit.open(id);
        self.credit.grant_credit(id, rows);
        self.emit(id, model::stream_control::Action::RequestRows(rows));
    }

    /// Cancels stream `id`: nothing more of it is wanted. Applied by the
    /// dispatcher's own thread (`apply_cancels`) -- which may be blocked waiting
    /// right now, so this only queues it, waking that thread. There the stream is
    /// failed (its reader, if it has one, gets an error saying so; a placeholder's
    /// handle is failed once created), everything queued for it dropped, and --
    /// credited, unless it already ended -- the peer is told to stop sending it
    /// with a `StreamControl{cancel}`, so its pump releases the stream's producer.
    /// A stream already gone is ignored; whatever of it is still on the wire (sent
    /// before the peer saw the cancel, up to its `end`) is discarded as it arrives.
    #[cfg_attr(not(test), allow(dead_code))] // Not used outside tests yet.
    pub(crate) fn cancel(&self, id: u64) {
        let _ = self.cancels.0.send(id);
    }

    /// A handle another thread can `cancel` streams with, see `cancel`.
    #[allow(dead_code)] // Test-support API; not every test run exercises it.
    pub(crate) fn canceller(&self) -> Sender<u64> {
        self.cancels.0.clone()
    }

    /// Applies every cancel requested so far, see `cancel`.
    fn apply_cancels(&mut self) {
        while let Ok(id) = self.cancels.1.try_recv() {
            if !self.sinks.contains_key(&id) {
                continue;
            }
            self.fail(id, data_error::<()>(cancelled_message()).unwrap_err());
        }
    }

    /// Forgets stream `id`, returning the streams its queued rows declared. A
    /// credited stream forgotten before its end is cancelled at the peer: nobody
    /// will ever read the rest of it.
    fn drop_sink(&mut self, id: u64) -> Vec<u64> {
        match self.sinks.remove(&id) {
            Some(mut sink) => {
                self.credit.forget(id);
                if id != TOP && !sink.ended && !matches!(sink.state, SinkState::Failed(_)) {
                    self.emit(id, model::stream_control::Action::Cancel(true));
                }
                sink.clear()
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

    /// A stream was just declared: cancel it at once if the exchange is already
    /// being finished (`finishing`, see `ExchangeHandle`) -- it was never going to
    /// be read either way -- otherwise, credited, ask for its first rows.
    fn declared(&mut self, id: u64) {
        if self.finishing {
            self.fail(id, data_error::<()>(cancelled_message()).unwrap_err());
        } else if self.credited() {
            self.grant_credit(id, INITIAL_CREDIT);
        }
    }

    /// Cancels every stream still open (declared or attached, not yet at its own
    /// `end`/`error` frame, not already failed) -- `ExchangeHandle::finish`'s own
    /// one-time sweep over whatever was already open when it was called; anything
    /// declared or attached after it runs is instead caught by `declared`, above.
    /// A stream already at its terminal frame is left alone: nothing is holding its
    /// writer up any more, and whatever of it already arrived stays readable.
    fn cancel_open(&mut self) {
        let ids: Vec<u64> = self
            .sinks
            .iter()
            .filter(|(_, sink)| !sink.ended && !matches!(sink.state, SinkState::Failed(_)))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            self.fail(id, data_error::<()>(cancelled_message()).unwrap_err());
        }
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
                self.declared(id);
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
        let row = deserialize_root::<Row>(sv.root as usize, &sv.elements, &mut state);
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
                let Some(item) = sink.queue.pop_front() else { return };
                match item {
                    SinkItem::Row(bytes, ids) => {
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
                        sink.front = Some(Ready::Chunk(bytes.into_boxed_slice()));
                    }
                    SinkItem::End => {
                        self.abandon(vec![id]);
                        return;
                    }
                    SinkItem::Error(e) => {
                        if let SinkState::Live { slot, .. } = &sink.state {
                            *slot.lock() = Some(e);
                        }
                        self.abandon(vec![id]);
                        return;
                    }
                }
            }
            let credited = self.control.is_some();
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
                    if credited && id != TOP {
                        sink.delivered += 1;
                        if sink.delivered == CREDIT_TOP_UP {
                            sink.delivered = 0;
                            self.grant_credit(id, CREDIT_TOP_UP);
                        }
                    }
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

    /// Queues `item` for stream `id` and hands over what its reader will take now.
    /// A row/chunk of a stream credit was granted for is counted against that
    /// credit first: one beyond it is a `Violation`, not queued. Terminal frames,
    /// and the top-level stream's rows, are never counted.
    pub(crate) fn push(&mut self, id: u64, item: SinkItem) -> PushResult {
        self.apply_cancels();
        // Nobody will ever decode a row of a stream that is gone or failed, so
        // nobody can ever get a handle to the streams it declares: forget their
        // placeholders, or they'd queue all their data for nothing (they used to be
        // cleaned up implicitly, when rows were decoded on arrival and dropped).
        let wanted = self.sinks.get(&id).is_some_and(|s| !matches!(s.state, SinkState::Failed(_)));
        if !wanted {
            // A stream already ended, failed or cancelled, abandoned, or dropped by
            // its reader. Whatever is still on the wire of it was sent before the
            // peer could know: discarded, not a violation.
            if let SinkItem::Row(_, ids) = item {
                self.abandon(ids);
            }
            return PushResult::Accepted;
        }
        let data = matches!(item, SinkItem::Row(..) | SinkItem::Chunk(_));
        if data && self.credit.try_consume(id) == Some(false) {
            if let SinkItem::Row(_, ids) = item {
                self.abandon(ids);
            }
            return PushResult::Violation;
        }
        let sink = self.sinks.get_mut(&id).expect("checked above");
        if !data {
            sink.ended = true;
        }
        sink.queue.push_back(item);
        self.flush(id);
        PushResult::Accepted
    }

    /// Whether some stream's reader is waiting with nothing queued for it.
    fn demand(&self) -> bool {
        self.sinks.values().any(|s| match &s.state {
            SinkState::Live { tx, .. } => !s.has_work() && sink_ready(tx),
            _ => false,
        })
    }

    /// The peer sent stream `id` more than it was granted: the exchange is over.
    /// Every stream still open is failed with an error saying so -- not just `id`'s
    /// own: a credit violation is fatal to the whole exchange, so there is no
    /// attempt to salvage any sibling stream that happened to still be within its
    /// own credit. Returns the message, for the caller (`dispatch`) to also record
    /// as this exchange's fatal error -- see `FatalSlot`.
    fn violation(&mut self, id: u64) -> String {
        let message = format!(
            "pup: protocol violation: the sender sent more of nested stream {} than was asked for",
            id
        );
        for sink in self.sinks.values() {
            if let SinkState::Live { slot, .. } = &sink.state {
                *slot.lock() = Some(data_error::<()>(message.clone()).unwrap_err());
            }
        }
        self.sinks.clear();
        message
    }
}

/// The `pup-stream-demux` thread's body -- see this module's doc comment.
///
/// Every row/chunk waits, encoded, in its stream's own queue until that stream's
/// reader asks for it (each nested stream's channel is a rendezvous one, so a send
/// succeeds only into a waiting reader's hands); a row is decoded only then (one
/// ahead, at most).
///
/// Credited, what is queued is bounded by what was asked for (`INITIAL_CREDIT` per
/// stream), so frames are taken off the wire -- from the source reader, which
/// reads them in wire order -- as soon as they arrive; except that while the
/// top-level stream (which isn't credited: its writer is held up by the transport
/// alone) has rows nobody took, only as below. Uncredited, frames are only taken
/// while
///
/// - nothing at all is queued (so at most one frame is read ahead -- and the
///   messages declaring streams, which come the same way, are always taken), or
/// - some stream's reader is waiting and nothing is queued for it: it needs
///   whatever frames precede its next one, or
/// - the exchange is being finished (`finishing`, see `ExchangeHandle`): every
///   stream still open was just cancelled (or, declared afterward, is cancelled the
///   instant it is -- see `declared`), so what's taken from here on is discarded as
///   it arrives, cheaply, rather than decoded and queued,
///
/// so a value nobody reads holds up its writer; but a stream that isn't read while
/// a sibling is, is queued without bound -- what credit exists to prevent.
fn dispatch(
    rx: Receiver<DispatchMsg>,
    finish_signal: Receiver<()>,
    env: Scope,
    control: Option<Sender<model::StreamControl>>,
    fatal: FatalSlot,
    on_violation: Option<Arc<dyn Fn() + Send + Sync>>,
) {
    let mut d = Dispatcher::new(env, control);
    let cancels = d.cancels.1.clone();
    // Whether `finish_signal` has disconnected without ever delivering a real
    // message -- the reader thread ending on its own, with nothing registered
    // with a `ResponseContext` (or the context itself dropped without calling
    // `finish_exchange`), rather than `ExchangeHandle::finish` actually asking to
    // finish. Selected on only while false, below, so a disconnect like that is
    // noticed once and then ignored, not spun on forever.
    let mut finish_channel_closed = false;
    loop {
        d.apply_cancels();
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
        let idle = !d.sinks.values().any(Sink::has_work);
        let top_backlog = d.sinks.get(&TOP).is_some_and(Sink::has_work);
        let take = !d.source_done && (d.finishing || idle || (d.credited() && !top_backlog) || d.demand());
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
        let finish_op =
            if !d.finishing && !finish_channel_closed { Some(sel.recv(&finish_signal)) } else { None };
        if msg_op.is_none() && txs.is_empty() && finish_op.is_none() {
            return;
        }
        let cancel_op = sel.recv(&cancels);
        let first_tx = msg_op.iter().chain(finish_op.iter()).count() + 1;
        for (_, tx) in &txs {
            match tx {
                SinkTx::Table(t) => sel.send(t),
                SinkTx::Binary(b) => sel.send(b),
            };
        }
        let i = sel.ready();
        if Some(i) == msg_op {
            match rx.try_recv() {
                Ok(DispatchMsg::Declare(id)) => {
                    d.sinks.insert(id, Sink::new(SinkState::Waiting));
                    d.declared(id);
                }
                Ok(DispatchMsg::Attach(id, tx, slot)) => d.attach(id, tx, slot),
                Ok(DispatchMsg::Item(id, item)) => {
                    if d.push(id, item) == PushResult::Violation {
                        let message = d.violation(id);
                        // Set before `rx` is dropped (below, by returning): the next
                        // frame `SourceReader` tries to hand over sees the channel
                        // gone and reports this exact error rather than a generic
                        // "the dispatcher thread failed" -- see `FatalSlot`.
                        *fatal.lock() = Some(data_error::<()>(message).unwrap_err());
                        // The universal "stop participating" response already
                        // happens via `fatal`/every open stream's error slot
                        // above; this is the *additional* "trusted parent also
                        // kills the child" half (see the design doc's "What
                        // 'tear down' means" section) -- e.g. `do`'s own
                        // SIGTERM-then-SIGKILL machinery against the `sudo`
                        // child it spawned, triggered here the instant the
                        // violation is detected rather than only once (if
                        // ever) something downstream happens to read the
                        // failed stream's handle.
                        if let Some(on_violation) = &on_violation {
                            on_violation();
                        }
                        return;
                    }
                }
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
        } else if Some(i) == finish_op {
            match finish_signal.try_recv() {
                Ok(()) => {
                    d.finishing = true;
                    d.cancel_open();
                }
                // Not a real request to finish -- see `finish_channel_closed`.
                Err(crossbeam::channel::TryRecvError::Disconnected) => finish_channel_closed = true,
                Err(crossbeam::channel::TryRecvError::Empty) => {}
            }
        } else if i == cancel_op {
            // Applied at the top of the loop.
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
/// fast as the streams are read (see `dispatch`). Left alone, a response holding
/// a nested stream the caller never reads can keep its writer running
/// indefinitely -- acceptable for ordinary completion (the exit-status backstop
/// tolerates this by polling rather than waiting, see `ResponseContext::
/// finish_exchange`'s doc comment), but not for a job being torn down outright
/// (explicit termination): sending on `cancel` makes the dispatcher cancel every
/// stream still open -- so its own reader, if any, sees it end early with an
/// error -- and from then on take every remaining frame off the wire, discarding
/// it as it arrives rather than queueing or decoding it, until `done` disconnects
/// once the reader thread has read the exchange to its end. Deliberately a real
/// message, not merely dropping the sender: the dispatcher also sees `cancel`
/// disconnect whenever the reader thread ends on its own (nothing registered
/// this handle with a `ResponseContext` to begin with, or the context itself was
/// dropped without ever calling `finish_exchange`) -- which must not itself
/// cancel anything still legitimately in flight, only an explicit send does (see
/// `dispatch`'s `finish_channel_closed`).
pub(crate) struct ExchangeHandle {
    cancel: Sender<()>,
    done: Receiver<()>,
}

impl ExchangeHandle {
    /// Cancels every stream of the exchange still open, and blocks until it has
    /// been read to its end -- so its writer (a child process, typically) is free
    /// to exit. A stream already read to completion is unaffected; one that wasn't
    /// is not guaranteed to be readable again afterward.
    ///
    /// **Must never be called from a thread this same exchange's own reader
    /// depends on to keep running** -- e.g. the thread reading the control
    /// pipe's own raw bytes and feeding them to the reader (`spawn_detagging_pump`'s
    /// own thread), or a thread that must itself keep relaying the cancel
    /// messages this call's own `cancel_open` is about to emit onto the wire
    /// (`do`'s "sudo:relay", `$remote.exec`'s `relay_remote_control`). Blocking
    /// such a thread on `done.recv()` here deadlocks: `done` only resolves once
    /// the reader thread finishes, which (for the cases above) can only happen
    /// once *this* call returns and lets the blocked thread go back to doing
    /// the very thing `done` is waiting on. Confirmed directly as a real
    /// deadlock, not a theoretical one, during this plan's own final review.
    /// `request_finish` is the non-blocking alternative for exactly those
    /// callers.
    pub(crate) fn finish(self) {
        // Blocks until the dispatcher is ready to receive (`cancel` is a
        // rendezvous channel) -- or returns at once if it's already gone, e.g. the
        // exchange had already finished on its own.
        let _ = self.cancel.send(());
        let _ = self.done.recv();
    }

    /// `finish`'s non-blocking half: sends the same `cancel` signal (still a
    /// short, safe wait for the dispatcher thread to be ready to receive it --
    /// that thread never depends on the caller to make progress, unlike the
    /// reader thread `finish`'s own `done.recv()` would wait on), then returns
    /// immediately, dropping `done` unread. Use this -- never `finish` -- from
    /// any thread that also owns relaying this exchange's own control traffic
    /// onto the wire, or that feeds the exchange's own reader its bytes; see
    /// `finish`'s own doc comment for why.
    pub(crate) fn request_finish(self) {
        let _ = self.cancel.send(());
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
    /// The dispatcher's finish signal, handed to it when it's started -- see
    /// `ExchangeHandle`.
    finish_signal: Option<Receiver<()>>,
    /// Where the dispatcher sends the `StreamControl` messages for the writer, when
    /// there is a way back to it -- see `Dispatcher`. Handed to it when it's started.
    control: Option<Sender<model::StreamControl>>,
    /// The dispatcher's fatal-error slot, shared with it once it's started -- see
    /// `FatalSlot`. `None` until `dispatcher()` has spawned it.
    fatal: Option<FatalSlot>,
    /// Called, at most once, the instant a credit violation is detected -- see
    /// `dispatch`'s own `on_violation` parameter. Handed to it when it's started.
    on_violation: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl SourceReader {
    fn dispatcher(&mut self) -> CrushResult<&Sender<DispatchMsg>> {
        if self.dispatch.is_none() {
            let (tx, rx) = bounded(16);
            let finish_signal = self.finish_signal.take().unwrap_or_else(|| bounded(0).1);
            let env = self.env.clone();
            let control = self.control.take();
            let fatal: FatalSlot = Arc::new(Mutex::new(None));
            self.fatal = Some(fatal.clone());
            let on_violation = self.on_violation.clone();
            thread::Builder::new()
                .name("pup-stream-demux".to_string())
                // Decodes rows as they're handed over, so needs the same stack as
                // `on_pup_stack`.
                .stack_size(PUP_STACK_SIZE)
                .spawn(move || dispatch(rx, finish_signal, env, control, fatal, on_violation))?;
            self.dispatch = Some(tx);
        }
        Ok(self.dispatch.as_ref().unwrap())
    }

    /// Hands `msg` to the dispatcher. Its only way to go away before the exchange
    /// is done is a fatal error (a credit violation, so far -- see `violation`) or a
    /// panic; on either, the instant this notices (the very next frame this side
    /// tries to hand over after the dispatcher stopped reading), it reports the
    /// specific error from `fatal` if one was left, so the reader loop
    /// (`run_value`/`run_top_table`) tears the whole exchange down with it at once
    /// instead of reading or buffering anything further.
    fn send(&mut self, msg: DispatchMsg) -> CrushResult<()> {
        if self.dispatcher()?.send(msg).is_err() {
            if let Some(e) = self.fatal.as_ref().and_then(|f| f.lock().take()) {
                return Err(e);
            }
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
            check_new_stream_id(r.stream_id, self.open.len(), &mut self.declared)?;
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
        let res = deserialize_root::<Row>(sv.root as usize, &sv.elements, &mut state);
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
///
/// With a `control` channel the exchange is credited: every nested stream's rows
/// are asked for, and cancelled, with `StreamControl` messages sent on it, which
/// the caller must deliver to the writer -- whose `Exchange` must then be
/// `Exchange::with_credit`, fed by them. Without one, the writer must not wait for
/// credit (`Exchange::new`). See `Dispatcher`.
pub(crate) fn spawn_reader(
    mut source: Box<dyn Read + Send>,
    env: &Scope,
    max_len: Option<usize>,
    initial: SinkCollector,
    mode: ReadMode,
    context: Option<&ResponseContext>,
    control: Option<Sender<model::StreamControl>>,
    on_violation: Option<Arc<dyn Fn() + Send + Sync>>,
) -> CrushResult<thread::JoinHandle<()>> {
    let env = env.clone();
    let (cancel_sender, cancel_rx) = bounded::<()>(0);
    let (done, done_receiver) = bounded::<()>(0);
    // Without a context nobody can ask to finish: the sender lives as long as the
    // reader thread, so the dispatcher never sees it disconnect.
    let keep_cancel_sender = match context {
        Some(context) => {
            context.register_exchange(ExchangeHandle { cancel: cancel_sender, done: done_receiver });
            None
        }
        None => Some(cancel_sender),
    };
    Ok(thread::Builder::new()
        .name("pup-stream-reader".to_string())
        // Deserializes every row, so needs the same stack as `on_pup_stack`.
        .stack_size(PUP_STACK_SIZE)
        .spawn(move || {
            // Dropped when this thread ends, for any reason: what `finish_exchange`
            // waits for.
            let _done = done;
            let _keep_cancel_sender = keep_cancel_sender;
            let mut reader = SourceReader {
                env,
                max_len,
                allow_streams: max_len.is_none(),
                declared: HashSet::new(),
                open: HashMap::new(),
                dispatch: None,
                finish_signal: Some(cancel_rx),
                control,
                fatal: None,
                on_violation,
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
    use crossbeam::channel::unbounded;
    use model::stream_control::Action;

    /// An uncredited dispatcher: grants nothing by itself, emits nothing.
    fn dispatcher() -> Dispatcher {
        Dispatcher::new(Scope::create_root(), None)
    }

    /// A credited dispatcher, and what it asks its peer for.
    fn credited() -> (Dispatcher, Receiver<model::StreamControl>) {
        let (tx, rx) = unbounded();
        (Dispatcher::new(Scope::create_root(), Some(tx)), rx)
    }

    fn row(len: usize, declares: Vec<u64>) -> SinkItem {
        // Never decoded by these tests: the bytes needn't be a real row.
        SinkItem::Row(vec![0u8; len], declares)
    }

    fn chunk() -> SinkItem {
        SinkItem::Chunk(vec![1, 2, 3])
    }

    fn declare(d: &mut Dispatcher, id: u64) {
        d.sinks.insert(id, Sink::new(SinkState::Waiting));
    }

    /// Attaches a live binary reader to stream `id`, whose channel holds `cap`
    /// chunks: a reader that takes everything handed to it (`cap` large), or one
    /// that never reads (`cap` 0, nobody receiving).
    fn live(d: &mut Dispatcher, id: u64, cap: usize) -> (Receiver<Box<[u8]>>, ErrorSlot) {
        let (tx, rx) = bounded(cap);
        let slot: ErrorSlot = Arc::new(Mutex::new(None));
        d.attach(id, SinkTx::Binary(tx), slot.clone());
        (rx, slot)
    }

    fn controls(rx: &Receiver<model::StreamControl>) -> Vec<(u64, Action)> {
        rx.try_iter().map(|c| (c.stream_id, c.action.expect("an action"))).collect()
    }

    #[test]
    fn initial_grant_is_thirty_two_and_batches_land_in_sixteens() {
        let mut d = dispatcher();
        declare(&mut d, 1);
        d.grant_credit(1, INITIAL_CREDIT);
        assert_eq!(INITIAL_CREDIT, 32);
        assert_eq!(CREDIT_TOP_UP, 16);
        for i in 0..32 {
            assert_eq!(d.push(1, row(10, vec![])), PushResult::Accepted, "row {}", i);
        }
        assert_eq!(d.credit.outstanding(1), Some(0));
        assert_eq!(d.push(1, row(10, vec![])), PushResult::Violation, "a 33rd row was never granted");

        // A credited dispatcher grants 32 by itself, as soon as a stream is
        // declared -- and nothing more until its reader has read 16.
        let (mut d, rx) = credited();
        let (_r, _slot) = live(&mut d, 1, 0);
        assert_eq!(controls(&rx), vec![(1, Action::RequestRows(32))]);
        for _ in 0..32 {
            assert_eq!(d.push(1, chunk()), PushResult::Accepted);
        }
        assert_eq!(d.push(1, chunk()), PushResult::Violation);
        assert!(controls(&rx).is_empty(), "nothing was read, so no top-up");
    }

    /// Task 3's own repro: a peer that oversends one stream by exactly one row has
    /// that row (and everything after it) rejected rather than queued, and the
    /// teardown `dispatch` performs on a `Violation` (`Dispatcher::violation`)
    /// reaches every open stream, not just the one that misbehaved -- no attempt
    /// to salvage a well-behaved sibling.
    #[test]
    fn a_frame_beyond_granted_credit_is_a_violation_detected_before_further_reads() {
        let mut d = dispatcher();
        declare(&mut d, 1);
        d.grant_credit(1, INITIAL_CREDIT);
        for i in 0..32 {
            assert_eq!(d.push(1, row(10, vec![])), PushResult::Accepted, "row {}", i);
        }
        assert_eq!(d.sinks[&1].queue.len(), 32, "every granted row was queued");

        // The 33rd row was never granted: a violation, and never queued at all.
        assert_eq!(d.push(1, row(10, vec![])), PushResult::Violation, "the 33rd row was never granted");
        assert_eq!(d.sinks[&1].queue.len(), 32, "the violating row itself was never queued");

        // Nothing past it is processed either: further oversends of the same
        // stream keep being rejected, never queued.
        for _ in 0..5 {
            assert_eq!(d.push(1, row(10, vec![])), PushResult::Violation);
        }
        assert_eq!(d.sinks[&1].queue.len(), 32, "still just the originally granted rows");

        // A sibling stream, still comfortably within its own credit and with a
        // live reader, to confirm the teardown `dispatch` performs on `Violation`
        // is universal, not per-stream.
        let (_r2, slot2) = live(&mut d, 2, 64);
        let message = d.violation(1);
        assert!(message.contains("protocol violation"), "{}", message);
        assert!(d.sinks.is_empty(), "every open stream is torn down, not just the violating one");
        assert!(
            slot2.lock().take().unwrap().message().contains("protocol violation"),
            "an unrelated, well-behaved sibling is failed too"
        );
    }

    #[test]
    fn consuming_sixteen_rows_signals_a_sixteen_row_top_up() {
        let (mut d, rx) = credited();
        // A reader that takes everything at once.
        let (r, _slot) = live(&mut d, 1, 64);
        assert_eq!(controls(&rx), vec![(1, Action::RequestRows(32))]);
        for _ in 0..15 {
            assert_eq!(d.push(1, chunk()), PushResult::Accepted);
        }
        assert_eq!(r.len(), 15, "every chunk was delivered");
        assert!(controls(&rx).is_empty(), "not before 16");
        d.push(1, chunk());
        assert_eq!(controls(&rx), vec![(1, Action::RequestRows(16))], "exactly once, at 16");
        for _ in 0..15 {
            d.push(1, chunk());
        }
        assert!(controls(&rx).is_empty(), "not twice");
        d.push(1, chunk());
        assert_eq!(controls(&rx), vec![(1, Action::RequestRows(16))], "and again at the next 16");
        // Granted 32 + 16 + 16, received 32: never more than 32 outstanding.
        assert_eq!(d.credit.outstanding(1), Some(32));
    }

    #[test]
    fn rows_pushed_but_not_delivered_signal_nothing() {
        let (mut d, rx) = credited();
        let (_r, _slot) = live(&mut d, 1, 0);
        controls(&rx);
        for _ in 0..20 {
            d.push(1, chunk());
        }
        assert!(controls(&rx).is_empty(), "queued is not read: no top-up");
    }

    #[test]
    fn cancel_releases_the_stream_and_further_pushes_are_rejected_or_ignored() {
        let (mut d, rx) = credited();
        let (_r, slot) = live(&mut d, 1, 0);
        d.push(1, chunk());
        d.push(1, chunk());
        controls(&rx);
        d.cancel(1);
        d.apply_cancels();
        assert!(!d.sinks.contains_key(&1), "the sink, and what it had queued, is gone");
        assert_eq!(d.credit.outstanding(1), None, "and so is its credit");
        assert_eq!(controls(&rx), vec![(1, Action::Cancel(true))], "the peer is told to stop");
        let e = slot.lock().take().expect("its reader is told why");
        assert!(e.message().contains("cancel"), "{}", e.message());
        // Late frames -- already on the wire when the cancel was sent -- are
        // discarded, not violations, and don't bring the stream back.
        for _ in 0..40 {
            assert_eq!(d.push(1, chunk()), PushResult::Accepted);
        }
        assert_eq!(d.push(1, SinkItem::End), PushResult::Accepted);
        assert!(!d.sinks.contains_key(&1));
        assert!(controls(&rx).is_empty());
    }

    /// A placeholder cancelled before its row is decoded: the handle that row
    /// creates later is failed at once.
    #[test]
    fn a_cancelled_placeholder_fails_the_handle_created_for_it_later() {
        let (mut d, rx) = credited();
        declare(&mut d, 1);
        d.grant_credit(1, INITIAL_CREDIT);
        declare(&mut d, 2);
        d.grant_credit(2, INITIAL_CREDIT);
        d.push(1, row(10, vec![2]));
        controls(&rx);
        d.cancel(1);
        d.apply_cancels();
        assert!(matches!(d.sinks[&1].state, SinkState::Failed(_)));
        assert!(!d.sinks.contains_key(&2), "what its dropped rows declared is forgotten");
        let mut sent = controls(&rx);
        sent.sort_by_key(|(id, _)| *id);
        assert_eq!(sent, vec![(1, Action::Cancel(true)), (2, Action::Cancel(true))], "both are cancelled at the peer");
        let (tx, _rx) = bounded::<Row>(0);
        let slot: ErrorSlot = Arc::new(Mutex::new(None));
        d.attach(1, SinkTx::Table(tx), slot.clone());
        assert!(!d.sinks.contains_key(&1));
        assert!(slot.lock().take().is_some(), "the handle should be failed");
    }

    #[test]
    fn log_error_and_outcome_frames_never_consume_credit() {
        let mut d = dispatcher();
        declare(&mut d, 1);
        d.grant_credit(1, 1);
        declare(&mut d, 2);
        d.grant_credit(2, 1);
        // The top-level stream's own rows, and its end (what a top-level `Error`
        // or outcome frame becomes, see `run_top_table`'s `close_top`), are not
        // credited at all.
        let (tx, _rx) = bounded::<Row>(100);
        d.attach(TOP, SinkTx::Table(tx), Arc::new(Mutex::new(None)));
        assert_eq!(d.push(TOP, row(10, vec![])), PushResult::Accepted);
        assert_eq!(d.push(TOP, SinkItem::End), PushResult::Accepted);
        assert_eq!(d.credit.outstanding(1), Some(1));
        // A nested stream's terminal frames don't count either.
        assert_eq!(d.push(2, SinkItem::Error(error::<()>("broke").unwrap_err())), PushResult::Accepted);
        assert_eq!(d.credit.outstanding(2), Some(1));
        assert_eq!(d.push(1, SinkItem::End), PushResult::Accepted);
        assert_eq!(d.credit.outstanding(1), Some(1), "still 1 available for an actual row");
        // (`Log` frames never reach the dispatcher at all: the source reader
        // hands them to the response context -- see `stream_mux_tests`.)
    }

    #[test]
    fn cancel_racing_with_a_sender_side_end_of_stream_does_not_panic_or_double_count() {
        // (a) The end arrives first, then a cancel for the stream it ended.
        let (mut d, rx) = credited();
        let (r, slot) = live(&mut d, 1, 64);
        d.push(1, chunk());
        d.push(1, SinkItem::End);
        assert!(!d.sinks.contains_key(&1), "ended and fully delivered");
        controls(&rx);
        d.cancel(1);
        d.apply_cancels();
        assert!(controls(&rx).is_empty(), "nothing to cancel at the peer: it's done");
        assert!(slot.lock().is_none(), "the clean end isn't turned into an error");
        assert_eq!(r.len(), 1);
        // An end queued but not read yet: the cancel drops it locally, still
        // without asking the peer to cancel a stream it already ended.
        let (_r2, _slot2) = live(&mut d, 2, 0);
        d.push(2, chunk());
        d.push(2, SinkItem::End);
        controls(&rx);
        d.cancel(2);
        d.apply_cancels();
        assert!(!d.sinks.contains_key(&2));
        assert!(controls(&rx).is_empty());

        // (b) The cancel goes out first; the end the sender had already started
        // writing arrives after it -- a legitimate race, not a violation.
        let (mut d, rx) = credited();
        let (_r, _slot) = live(&mut d, 1, 0);
        d.cancel(1);
        d.apply_cancels();
        assert_eq!(controls(&rx), vec![(1, Action::RequestRows(32)), (1, Action::Cancel(true))]);
        assert_eq!(d.push(1, chunk()), PushResult::Accepted);
        assert_eq!(d.push(1, SinkItem::End), PushResult::Accepted);
        assert!(controls(&rx).is_empty(), "cancelled once only");
        d.cancel(1);
        d.apply_cancels();
        assert!(controls(&rx).is_empty(), "a second cancel is a no-op");
    }

    /// The writing side's half: a pump waiting for credit gets it, one row per
    /// grant, and is released by a cancel.
    #[test]
    fn the_send_ledger_blocks_until_granted_and_is_released_by_cancel() {
        let credit = Credit::new();
        credit.open(5);
        assert!(!credit.try_acquire(5));
        credit.grant_credit(5, 2);
        assert!(credit.try_acquire(5));
        assert!(credit.try_acquire(5));
        assert!(!credit.try_acquire(5));
        let waiter = {
            let credit = credit.clone();
            thread::spawn(move || credit.acquire(5))
        };
        thread::sleep(std::time::Duration::from_millis(50));
        assert!(!waiter.is_finished(), "no credit: the pump waits");
        credit.cancel(5);
        assert!(!waiter.join().unwrap(), "cancelled: the pump gives up");
        // Credit or cancels for a stream that isn't (or is no longer) open are
        // ignored.
        credit.forget(5);
        credit.grant_credit(5, 10);
        credit.cancel(6);
        assert_eq!(credit.outstanding(5), None);
        assert_eq!(credit.outstanding(6), None);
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
    }

    #[test]
    fn a_row_of_a_failed_stream_abandons_the_streams_it_declares() {
        let mut d = dispatcher();
        declare(&mut d, 1);
        d.fail(1, error::<()>("broke").unwrap_err());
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
        d.abandon(vec![2]);
        assert!(d.sinks.is_empty());
    }
}
