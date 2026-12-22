/**
This file implements the crush equivalent of a pipe from a regular shell.

Unlike normal pipes, these pipes can send *any* crush value, but they are limited to sending data
between threads inside of a single process. The most important use case is to send a single value
of the type TableInputStream.
 */
use std::collections::HashMap;
use std::sync::Arc;
use parking_lot::Mutex;
use crate::lang::data::table::ColumnType;
use crate::lang::data::table::Row;
use crate::lang::errors::{CrushError, CrushResult, error, terminate};
use crate::lang::job_control::{
    JobController, OnControlDisconnect, StreamControlMessage, block_while_paused, new_controller,
};
use crate::lang::pipe::SenderType::{BlackHole, LastElement, Pipeline, Printer};
use crate::lang::state::handles::JobHandle;
use crate::lang::threads::{JobThreads, ThreadStore};
use crate::lang::value::Value;
use crate::lang::value::value_type::ValueTypeExt;
use chrono::Duration;
use crossbeam::channel::{Receiver, Select, Sender, bounded, unbounded};
use crossbeam::select;

#[derive(Clone)]
enum SenderType {
    LastElement(Sender<Value>),
    Printer(Sender<Value>, Arc<PrintProgress>),
    Pipeline(Sender<Value>),
    BlackHole,
}

#[derive(Clone)]
pub struct ValueSender {
    sender_type: SenderType,
}

impl ValueSender {
    pub fn send(&self, cell: Value) -> CrushResult<()> {
        match &self.sender_type {
            LastElement(s) | Pipeline(s) => Ok(s.send(cell)?),
            Printer(s, progress) => {
                progress.note_sent();
                s.send(cell).map_err(|e| {
                    // Never reached the printer, so nothing will ever print it.
                    progress.note_printed();
                    CrushError::from(e)
                })
            }
            BlackHole => Ok(()),
        }
    }

    /// For the printer pipe only: a receiver that fires once every value sent
    /// through this pipe so far -- including the caller's own, if it has already
    /// been sent -- has been fully printed. `None` for any other kind of pipe.
    ///
    /// The pretty-printer takes a value off this pipe and prints it on its own
    /// thread, so a successful `send` only means it has *started*. Code that must
    /// not race ahead of the output, like the interactive loop putting the
    /// terminal back in raw mode for the next prompt, waits on this.
    pub fn printed_signal(&self) -> Option<Receiver<()>> {
        match &self.sender_type {
            Printer(_, progress) => Some(progress.printed_signal()),
            _ => None,
        }
    }

    pub fn empty(&self) -> CrushResult<()> {
        self.send(Value::Empty)
    }

    pub fn initialize(&self, signature: &[ColumnType]) -> CrushResult<TableOutputStream> {
        let (output, input) = streams(signature)?;
        self.send(input.into())?;
        Ok(output)
    }

    pub fn is_pipeline(&self) -> bool {
        match self.sender_type {
            LastElement(_) => false,
            Printer(..) => false,
            Pipeline(_) => true,
            BlackHole => false,
        }
    }

    /// Whether this is specifically the interactive session's own pretty-printer
    /// (see `create_pretty_printer`) -- as opposed to `LastElement` (a statement
    /// whose value is being captured, e.g. inside a closure or `$(...)`),
    /// `BlackHole` (a non-last script statement, whose value is discarded), or
    /// `Pipeline` (a further downstream stage). `Job::eval` uses this, not
    /// `!is_pipeline()`, to decide whether to register a stream-done listener
    /// (see `StreamId`): `BlackHole` is also `!is_pipeline()`, but nothing ever
    /// drains a value sent there, so a listener registered against it would
    /// wait forever for a notification that can never come.
    pub fn is_printer(&self) -> bool {
        matches!(self.sender_type, Printer(..))
    }
}

/// `Channel` is a real, possibly-cross-thread `bounded(1)` receiver -- needed whenever
/// the value might come from another thread. `Immediate` is a value already known at
/// construction time (there is nothing to wait for, ever): `empty_channel()`'s whole
/// purpose is exactly this case, and building it used to mean allocating a real
/// channel just to hold one `Value::Empty` that most callers (anything going through
/// `ValueReceiver::recv_or`) never even read, since they check `is_pipeline()` first
/// and never call `recv` at all.
#[derive(Clone)]
enum ReceiverKind {
    Channel(Receiver<Value>),
    Immediate(Value),
}

impl std::fmt::Debug for ReceiverKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            // Value doesn't implement Debug, same reason crossbeam's own Receiver
            // Debug impl (which this otherwise mirrors) doesn't print its contents.
            ReceiverKind::Channel(_) => f.write_str("Channel { .. }"),
            ReceiverKind::Immediate(_) => f.write_str("Immediate { .. }"),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ValueReceiver {
    receiver: ReceiverKind,
    is_pipeline: bool,
    /// Whether this is the no-input placeholder given to the first command of a
    /// `$(...)` substitution (`substitution_input_channel`), so a command that needs
    /// input can explain that a substitution runs right away, with nothing piped in.
    in_substitution: bool,
}

impl ValueReceiver {
    pub fn recv(&self) -> CrushResult<Value> {
        match &self.receiver {
            ReceiverKind::Channel(r) => Ok(r.recv()?),
            ReceiverKind::Immediate(v) => Ok(v.clone()),
        }
    }

    /// Like `recv`, but also races against `control` for a `Pause` message -- used by
    /// `Job::eval` to notice a job it's waiting on getting paused (e.g. via Ctrl-Z) and
    /// stop blocking instead of leaving the calling thread -- for a plain top-level
    /// statement, the interactive session's own main thread -- stuck until *something*
    /// resumes the job, which the user has no way to ask for if that thread never
    /// returns to the prompt in the first place. `Resume`/`Terminate` arriving here
    /// (rather than on whatever job-specific channel actually handles them, e.g.
    /// `cmd::wait_for_child`) don't need this call to do anything special, so they're
    /// ignored and waiting continues. Returns `Ok(None)` if `Pause` won the race --
    /// `self` is still perfectly usable afterwards, nothing about it is consumed, so a
    /// later `recv`/`recv_or_pause` call can still pick up the eventual real value.
    pub fn recv_or_pause(
        &self,
        control: &Receiver<StreamControlMessage>,
    ) -> CrushResult<Option<Value>> {
        let receiver = match &self.receiver {
            ReceiverKind::Channel(r) => r,
            // Nothing to race: the value has been known since construction, so there
            // was never anything for a `Pause` arriving on `control` to interrupt.
            ReceiverKind::Immediate(v) => return Ok(Some(v.clone())),
        };
        loop {
            select! {
                recv(receiver) -> v => return Ok(Some(v?)),
                recv(control) -> msg => match msg? {
                    // A `Pause` seen here can already be stale: `fg` registers a fresh
                    // controller against a job that's still `Paused` from before, and
                    // that registration itself replays the job's already-settled state
                    // to catch it up (see `JobHandle::register_command`) -- but `fg`
                    // immediately calls `resume_foreground` right after registering,
                    // which broadcasts a real `ResumeForeground` to every registered
                    // controller, including this brand new one. Both land in this same
                    // channel, in that order, before this call ever looks at either --
                    // reacting to the replayed `Pause` alone, without checking what's
                    // already queued right behind it, would wrongly treat an
                    // already-resumed job as still paused (confirmed directly via
                    // tests/fg_handles_second_pause.crush intermittently failing: a
                    // second, *genuine* pause landing on the very next heartbeat of a
                    // scheduled job could never distinguish itself from this one, since
                    // both looked identical from here). Drain whatever's already
                    // queued, without blocking, before committing to `Pause`'s own
                    // meaning -- a `Resume`/`ResumeForeground` already behind it means
                    // the job isn't paused anymore as of right now, which is the
                    // question this call is actually answering. Tracked in arrival
                    // order, not just "was a Resume seen at all": a Pause can be
                    // followed by a Resume *and then another, later, genuine Pause*
                    // already queued too, whose net effect is still "paused" -- only
                    // the last message in the drained batch decides.
                    StreamControlMessage::Pause => {
                        let mut still_paused = true;
                        while let Ok(next) = control.try_recv() {
                            match next {
                                StreamControlMessage::Resume
                                | StreamControlMessage::ResumeForeground => {
                                    still_paused = false;
                                }
                                StreamControlMessage::Pause => {
                                    still_paused = true;
                                }
                                StreamControlMessage::Terminate => {}
                            }
                        }
                        if still_paused {
                            return Ok(None);
                        }
                    }
                    StreamControlMessage::Resume
                    | StreamControlMessage::ResumeForeground
                    | StreamControlMessage::Terminate => {}
                },
            }
        }
    }

    /// Like `recv`, but relays `extra` -- already fully-encoded frame bytes, e.g.
    /// `pup_inner`'s "pup-relay" thread's own `StreamControl` credit grants for a
    /// forwarded-input stream -- to `destination` as they arrive, instead of leaving
    /// them to build up unread until this call returns.
    ///
    /// Why this exists: `pup_inner`'s own closure runs concurrently with its
    /// "serializer" thread, which used to just call plain `recv()` and only start
    /// draining `extra` afterwards (inside `write_long_lived`). If the closure's own
    /// result depends on first reading from the forwarded input (`count`, `sum`,
    /// `sort`, even just `head 1`) that input's pump can't make progress without a
    /// credit grant arriving on the *wire* -- which can't happen while this call is
    /// the only thing standing between `extra`'s producer and `destination`. The
    /// result was a real, unconditional deadlock (confirmed directly: even reading
    /// only the first row of an unbounded stream hung), not just a slow-path
    /// inefficiency -- see docs/superpowers/specs/2026-11-28-pup-pull-based-flow-
    /// control-design.md for the credit design this breaks the deadlock within.
    /// Relaying here, while still waiting for the value, breaks the cycle: the grant
    /// reaches the wire as soon as it exists, regardless of whether the value this
    /// call is waiting for exists yet.
    ///
    /// Once `extra` disconnects (every stream it could have carried credit for has
    /// ended or was never credited), falls back to a plain, non-relaying wait for the
    /// rest of this call -- matching `stream_mux::run_mux`'s own "stop selecting on
    /// extra once it's gone, keep going on everything else" rule.
    pub fn recv_relaying_extra(
        &self,
        mut extra: Option<&Receiver<Vec<u8>>>,
        destination: &mut impl std::io::Write,
    ) -> CrushResult<Value> {
        let receiver = match &self.receiver {
            ReceiverKind::Channel(r) => r,
            // Nothing to relay against: the value has been known since construction,
            // so there was never a wait for `extra`'s own grants to break.
            ReceiverKind::Immediate(v) => return Ok(v.clone()),
        };
        loop {
            let Some(extra_receiver) = extra else {
                return Ok(receiver.recv()?);
            };
            select! {
                recv(receiver) -> v => return Ok(v?),
                recv(extra_receiver) -> bytes => match bytes {
                    Ok(bytes) => {
                        // Flushed explicitly: `destination` is block-buffered (e.g.
                        // `StdoutWriter`, a pipe once stdout isn't a terminal), and
                        // nothing else is expected to write anything else until the
                        // value this call is waiting for exists -- the exact
                        // circularity this method exists to break. Without this,
                        // these bytes just sit in that buffer forever, never reaching
                        // the peer whose own progress depends on seeing them. Confirmed
                        // directly: the relay write alone wasn't enough, only adding
                        // this flush actually unblocked the minimal repro.
                        destination.write_all(&bytes)?;
                        destination.flush()?;
                    }
                    Err(_) => extra = None,
                },
            }
        }
    }

    pub fn recv_timeout(&self, timeout: std::time::Duration) -> CrushResult<Value> {
        match &self.receiver {
            ReceiverKind::Channel(r) => Ok(r.recv_timeout(timeout)?),
            ReceiverKind::Immediate(v) => Ok(v.clone()),
        }
    }

    pub fn is_pipeline(&self) -> bool {
        self.is_pipeline
    }

    /// See the `in_substitution` field.
    pub fn in_substitution(&self) -> bool {
        self.in_substitution
    }

    /// The standard way for a command whose subject can be given either as an argument
    /// (`cmd $value`) or piped in (`$value | cmd`) to read that subject: if a pipe is
    /// actually connected, the value flowing through it always wins, regardless of
    /// whether `value` (typically the command's own optional argument) was also given
    /// -- a command later in a pipeline can't opt out of receiving its predecessor's
    /// output, so preferring the pipe is the only choice that can't silently ignore
    /// real input. With no pipe connected, `value` is used, and it's an error for
    /// neither to be present. Keeping this in one place (rather than every such command
    /// reimplementing the same `if is_pipeline() {...} else {...}` check) is what keeps
    /// them all actually consistent -- see `dir`/`member`/`typeof` for callers.
    pub fn recv_or(&self, value: Option<Value>) -> CrushResult<Value> {
        if self.is_pipeline() {
            self.recv()
        } else {
            value.ok_or_else(|| "No value specified".into())
        }
    }
}

/**
A Sender that will drop any data sent to it at once.
 */
pub fn black_hole() -> ValueSender {
    ValueSender {
        sender_type: BlackHole,
    }
}

/**
A receiver that when read will return a single instance of Value::Empty
 */
pub fn empty_channel() -> ValueReceiver {
    ValueReceiver {
        receiver: ReceiverKind::Immediate(Value::Empty),
        is_pipeline: false,
        in_substitution: false,
    }
}

/// Like `empty_channel`, but for the first command of a `$(...)` substitution:
/// see `ValueReceiver::in_substitution`.
pub fn substitution_input_channel() -> ValueReceiver {
    ValueReceiver {
        in_substitution: true,
        ..empty_channel()
    }
}

/// A receiver that when read will return `value`, already in hand -- unlike
/// `empty_channel`, `is_pipeline` is `true`: this is for a value that really
/// did come from a real pipeline upstream (e.g. `users.rs`'s own `do`,
/// forwarding its own `context.input` into the closure it runs remotely), not
/// a placeholder standing in for "no real input", so a command checking
/// `context.input.is_pipeline()` (e.g. `schedule`'s own heartbeat-vs-piped
/// check) sees it the same way it would have seen the original.
pub fn immediate_pipeline_value(value: Value) -> ValueReceiver {
    ValueReceiver {
        receiver: ReceiverKind::Immediate(value),
        is_pipeline: true,
        in_substitution: false,
    }
}

#[derive(Clone)]
pub struct TableOutputStream {
    sender: Sender<Row>,
    control: Option<Receiver<StreamControlMessage>>,
    types: Arc<[ColumnType]>,
}

impl TableOutputStream {
    pub fn send(&self, row: Row) -> CrushResult<()> {
        match &self.control {
            None => Ok(self.sender.send(row)?),
            Some(control) => {
                select! {
                    send(self.sender, row) -> res => Ok(res?),
                    recv(control) -> message => match message {
                        Ok(StreamControlMessage::Terminate) => {
                            terminate()
                        }
                        Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) => {
                            self.send(row)
                        }
                        Ok(StreamControlMessage::Pause) => {
                            block_while_paused(control, OnControlDisconnect::Propagate)?;
                            self.send(row)
                        }
                        Err(err) => {Err(err.into())}
                    },
                }
            }
        }
    }

    /// Handle any pending control message, e.g. from the user pressing Ctrl-C, without sending a
    /// row. `send` does this as part of sending, but a command that waits for a long time between
    /// rows, like one waiting for events, needs to check in between to stop in time. Returns an
    /// error if the job has been terminated, and blocks while it is paused.
    pub fn poll_control(&self) -> CrushResult<()> {
        let Some(control) = &self.control else {
            return Ok(());
        };
        loop {
            match control.try_recv() {
                Ok(StreamControlMessage::Terminate) => return terminate(),
                Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) => {}
                Ok(StreamControlMessage::Pause) => {
                    block_while_paused(control, OnControlDisconnect::Propagate)?
                }
                Err(_) => return Ok(()),
            }
        }
    }

    pub fn types(&self) -> &[ColumnType] {
        &self.types
    }

    /// The stream's columns, shared: cloning them never copies the column list.
    pub fn column_types(&self) -> &Arc<[ColumnType]> {
        &self.types
    }

    /// The raw sending half of this stream's channel, for pup's stream
    /// demultiplexer (`serialization::stream_mux`), which needs non-blocking
    /// `try_send` and `Select`-based sends to feed many streams from one thread
    /// without any one full stream blocking the rest. Only meaningful for a stream
    /// with no control channel (as `streams()` creates them).
    pub(crate) fn into_sender(self) -> Sender<Row> {
        self.sender
    }

    pub fn interruptible(self) -> (TableOutputStream, JobController) {
        let (control_receiver, controller) = new_controller();
        (
            TableOutputStream {
                sender: self.sender,
                control: Some(control_receiver),
                types: self.types,
            },
            controller,
        )
    }

    /// This stream's own control channel, if any -- a clone of the `Receiver` half, not
    /// a new subscription. A plain `TableOutputStream::clone()` (as when fanning a
    /// single interruptible stream out across several worker threads, the way
    /// `$stream.group` does) clones this along with everything else, and a crossbeam
    /// `Receiver` clone is another handle onto the *same* queue, not a broadcast
    /// subscription -- a control message sent once is only ever delivered to whichever
    /// one clone's `select!`/`try_recv()` claims it first, never to every clone. A
    /// caller that needs every one of several concurrent consumers to see every message
    /// needs its own fan-out (see `stream::group`'s `spawn_control_fanout`), built from
    /// this getter plus `with_control`.
    pub fn control(&self) -> Option<Receiver<StreamControlMessage>> {
        self.control.clone()
    }

    /// Replaces this stream's control channel -- the write-side counterpart of
    /// `control()`, for handing a clone its own dedicated receiver (e.g. one leg of a
    /// fan-out) instead of the shared one an ordinary `clone()` would have given it.
    pub fn with_control(mut self, control: Receiver<StreamControlMessage>) -> Self {
        self.control = Some(control);
        self
    }
}

/// A globally unique id assigned to every `TableInputStream` at creation (see
/// `streams()`), used by `GlobalState::register_stream_listener`/
/// `notify_stream_done` so a caller about to hand a stream off to something else
/// entirely -- `Job::eval`, to the pretty-printer -- can learn exactly when *that
/// specific stream* has been fully consumed. This is deliberately not answered by
/// asking whether the stream's own producer thread has exited: a command's
/// producer finishing says nothing about whether whatever's actually consuming
/// the stream (e.g. a separately spawned, untracked print thread -- see
/// `PrettyPrinter::spawn_print`'s own doc comment) has finished with it, and
/// polling thread liveness on a timer to approximate an answer is inherently
/// racy regardless of the timeout chosen (confirmed directly: the 250ms version
/// of this code lost that race reliably in one real scenario and could not have
/// been made reliable by tuning the number).
#[derive(Clone, Copy, Eq, PartialEq, Hash, Debug)]
pub struct StreamId(u64);

static NEXT_STREAM_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl StreamId {
    pub fn new() -> StreamId {
        StreamId(NEXT_STREAM_ID.fetch_add(1, std::sync::atomic::Ordering::SeqCst))
    }
}

#[derive(Clone)]
pub struct TableInputStream {
    receiver: Receiver<Row>,
    types: Arc<[ColumnType]>,
    id: StreamId,
    /// The job (if any) still responsible for producing this stream's rows, tagged by
    /// `GlobalState::recv_job_result` when it hands back a `Value::TableInputStream`
    /// without waiting for that job to fully finish first. Checked once the stream is
    /// actually drained to the end -- see `resolve_end_of_stream_error`.
    ///
    /// A *cloned `JobHandle`*, not just its bare `JobId`: `JobId` numbers are recycled
    /// (`GlobalState`'s `next_id` hands out the smallest currently-unused one) the moment
    /// nothing still holds a strong reference to that job's `JobHandle` -- which, once
    /// this same producer job's threads finish and get joined (removing their
    /// `ThreadData`, the only other thing keeping it alive), would otherwise be *this
    /// tag itself*. If the id got recycled and reassigned to some unrelated later job
    /// before this stream is ever drained, joining "by id" would wait on the wrong job
    /// entirely -- confirmed in practice as a real, reproducible deadlock where a job's
    /// own recycled id got reassigned to the very job trying to read its result. Holding
    /// the handle keeps the id reserved for as long as this tag can still reference it.
    ///
    /// Shared (`Arc<Mutex<...>>`), not a plain field: `TableInputStream` is `Clone`, and
    /// a stream captured into a variable (e.g. `$a := $(...)`) commonly gets cloned again
    /// for actual reading (`Value::stream()`'s `interruptible()` wrapper clones it) --
    /// every one of those clones must see the *same* tag, and in particular must all see
    /// it cleared once resolved. A plain, per-clone `Option` would let the reading
    /// clone's own copy resolve (and get reaped) while `$a`'s own separate copy keeps
    /// holding its own `JobHandle` clone forever, keeping the job's `JobControlData`
    /// alive and reporting it as still live (e.g. to `exit`) even though its
    /// stream had already been fully, successfully drained.
    ///
    /// The `Vec<ThreadHandle>` riding alongside `JobHandle`/`ThreadStore` is what keeps
    /// `ThreadStore::reap`'s unscoped sweep from stealing this job's own threads for as
    /// long as this stream (any clone of it) still exists, whether or not it's ever
    /// actually drained -- see `ThreadHandle`'s own doc comment. Dropped (releasing the
    /// claim) the moment this tag is taken in `resolve_end_of_stream_error`, or when
    /// the whole stream is dropped unread.
    ///
    /// A boxed closure, not the `(JobHandle, ThreadStore, Vec<ThreadHandle>)` tuple this
    /// used to be directly: `with_producer_job` (below) is still the common case -- a
    /// real crush job -- but `serialization::deserialize_reader`'s own background
    /// reader thread (see that function's own doc comment) isn't a tracked crush job at
    /// all, just a plain spawned thread, and needs the exact same "recover the real
    /// trailing error instead of a bare disconnection" treatment. `with_producer` is the
    /// lower-level entry point that one uses directly.
    producer: Arc<Mutex<Option<Box<dyn FnOnce() -> CrushResult<()> + Send>>>>,
    /// A second, independent slot alongside `producer`, used only by
    /// `with_producer_job`'s own "join this job's long-lived threads" closure.
    /// Kept separate rather than sharing `producer`'s slot: a stream's `producer`
    /// hook may already be doing something else specific to *this* stream (e.g.
    /// pup's own per-stream error-slot hook, installed when a nested stream
    /// reference is first deserialized), and overwriting that would silently
    /// discard it. Both slots, when present, are resolved together -- see
    /// `resolve_end_of_stream_error`. Only ever installed for a stream known to be
    /// safe to block synchronously on (see `with_producer_job`'s own doc comment);
    /// for anything else, callers use a detached thread instead (see
    /// `src/builtins/users.rs`'s `defer_thread_join`).
    job_join: Arc<Mutex<Option<Box<dyn FnOnce() -> CrushResult<()> + Send>>>>,
}

impl TableInputStream {
    /// This stream's own globally unique id -- see `StreamId`'s own doc comment.
    /// Every clone of this same stream shares it (it's a plain `Copy` value, set
    /// once at `streams()`'s own construction time, not reassigned by `clone()`).
    pub fn id(&self) -> StreamId {
        self.id
    }

    /// Lower-level than `with_producer_job`: tags this stream with an arbitrary
    /// closure, run at most once, the first time a real disconnection is resolved (see
    /// `resolve_end_of_stream_error`) -- `with_producer_job` is just this with the
    /// common "join a real crush job" closure already built in.
    pub fn with_producer(&self, resolve: impl FnOnce() -> CrushResult<()> + Send + 'static) {
        *self.producer.lock() = Some(Box::new(resolve));
    }

    /// Tags this stream with the job still producing it, so a later real read-to-the-end
    /// can join that job's threads and surface a trailing error instead of silently
    /// treating early termination as clean end-of-stream -- see
    /// `GlobalState::recv_job_result`'s doc comment for the full explanation of why this
    /// is deferred rather than done eagerly, and this struct's own `producer` field doc
    /// for why a full `JobHandle` is held rather than just its `JobId`. `handles` is
    /// this job's own still-outstanding `ThreadHandle`s (see `Job::eval`'s doc comment)
    /// -- held here, protecting them from `ThreadStore::reap`'s unscoped sweep, for as
    /// long as this stream itself lives.
    pub fn with_producer_job(&self, job: JobHandle, threads: ThreadStore, handles: JobThreads) {
        // Goes in `job_join`, never `producer` -- see `job_join`'s own field doc
        // comment. `handles` just needs to be kept alive until `join_job` runs, not
        // used by it directly -- moving it into the closure is what keeps it alive
        // that long.
        *self.job_join.lock() = Some(Box::new(move || {
            let _handles = handles;
            threads.join_job(job.id())
        }));
    }

    /// A disconnected channel looks identical whether the producer finished cleanly or
    /// failed partway through, after already having handed back this stream's handle
    /// (see `GlobalState::recv_job_result`'s doc comment for why that handoff can happen
    /// before the producer is actually done). If this stream was tagged with the job
    /// still producing it, and `err` really is a disconnection (not e.g. `recv_timeout`
    /// simply running out of time with the producer still legitimately running -- joining
    /// here would incorrectly block on that instead of just reporting the timeout), join
    /// every thread under that job now -- by construction a genuine disconnection only
    /// happens once they've all actually exited, so this never blocks on anything that
    /// isn't already finished -- and surface a real error from any of them instead of
    /// `err`, the generic disconnection one `err` would otherwise be.
    ///
    /// The tag is taken (cleared), not just read, so this only ever joins once even if
    /// several clones of this same stream all reach end-of-stream (harmless but
    /// pointless to repeat), and so every clone sees it gone afterward -- see the
    /// `producer` field's own doc comment for why that sharing is essential. The tagged
    /// `handles` are kept alive (not dropped) through the `join_job` call below -- see
    /// `ThreadHandle`'s own doc comment for why that's what makes this join reliably
    /// see the real result instead of racing `reap`'s unscoped sweep for it.
    fn resolve_end_of_stream_error(&self, err: CrushError) -> CrushError {
        if !err.is_disconnected() {
            return err;
        }
        // Both slots are resolved, unconditionally -- `job_join` must run its own
        // join whether or not `producer` already found a real error, not only when
        // it didn't (its whole purpose here is making sure that job's threads
        // actually get joined). `producer`'s own result wins when both report one:
        // it is the more specific, stream-level check; `job_join` is a generic
        // fallback for the plain "no one else is watching this job" case.
        let producer_err = self.producer.lock().take().and_then(|resolve| resolve().err());
        let job_join_err = self.job_join.lock().take().and_then(|resolve| resolve().err());
        producer_err.or(job_join_err).unwrap_or(err)
    }

    pub fn get(&self, idx: i128) -> CrushResult<Row> {
        let mut i = 0i128;
        loop {
            match self.recv() {
                Ok(row) => {
                    if i == idx {
                        return Ok(row);
                    }
                    i += 1;
                }
                Err(_) => return error("Index out of bounds"),
            }
        }
    }

    pub fn interruptible(&self) -> (Stream, JobController) {
        let (control_receiver, controller) = new_controller();

        (
            Box::from(InterruptibleTableInputStream {
                input: self.clone(),
                control: control_receiver,
            }),
            controller,
        )
    }

    pub fn recv(&self) -> CrushResult<Row> {
        match self.receiver.recv() {
            Ok(row) => self.validate(row),
            Err(err) => Err(self.resolve_end_of_stream_error(err.into())),
        }
    }

    pub fn recv_timeout(&self, timeout: Duration) -> CrushResult<Row> {
        match self.receiver.recv_timeout(timeout.to_std().unwrap()) {
            Ok(row) => self.validate(row),
            Err(err) => Err(self.resolve_end_of_stream_error(err.into())),
        }
    }

    pub fn types(&self) -> &[ColumnType] {
        &self.types
    }

    /// The stream's columns, shared: cloning them never copies the column list.
    pub fn column_types(&self) -> &Arc<[ColumnType]> {
        &self.types
    }

    fn validate(&self, row: Row) -> CrushResult<Row> {
        if row.cells().len() != self.types.len() {
            return error(format!(
                "Pipeline expected rows to have {} columns, but received row with {} columns.",
                self.types.len(),
                row.cells().len()
            ));
        }
        // Each cell is stored in a column of a declared type, so checked by `stores`: a
        // list or dict by the element types it declares, never by what it holds now.
        for (c, ct) in row.cells().iter().zip(self.types.iter()) {
            if !ct.cell_type.stores(c) {
                return error(
                    format!(
                        "Pipeline expected column `{}` to be of type `{}`, but was of type `{}`.",
                        ct.name(),
                        ct.cell_type.brief(),
                        c.value_type().brief(),
                    )
                    .as_str(),
                );
            }
        }
        Ok(row)
    }
}

/**
A Sender/Receiver pair that is bounded to only one Value on the wire before blocking.
 */
/// Shared by `pipe`/`last_element`/`printer_pipe`: all three build a `bounded(1)`
/// channel and wrap its two ends the same way -- the sender in whichever
/// `SenderType` variant `wrap` constructs, the receiver always in
/// `ReceiverKind::Channel` -- differing only in that variant and in whether the
/// result counts as a pipeline value.
fn bounded_value_pipe(
    wrap: impl FnOnce(Sender<Value>) -> SenderType,
    is_pipeline: bool,
) -> (ValueSender, ValueReceiver) {
    let (send, recv) = bounded(1);
    (
        ValueSender {
            sender_type: wrap(send),
        },
        ValueReceiver {
            receiver: ReceiverKind::Channel(recv),
            is_pipeline,
            in_substitution: false,
        },
    )
}

pub fn pipe() -> (ValueSender, ValueReceiver) {
    bounded_value_pipe(Pipeline, true)
}

pub fn last_element() -> (ValueSender, ValueReceiver) {
    bounded_value_pipe(LastElement, false)
}

struct InterruptibleTableInputStream {
    input: TableInputStream,
    control: Receiver<StreamControlMessage>,
}

impl TableStreamReader for InterruptibleTableInputStream {
    fn read(&mut self) -> CrushResult<Row> {
        loop {
            select! {
                // Delegating to self.input's own validate()/resolve_end_of_stream_error()
                // (rather than a raw `Ok(r?)`, which used to be here) matters for the
                // same reason TableInputStream::recv() does it: a disconnection here must
                // still be checked against this stream's tagged producer job, to recover
                // a real trailing error instead of reporting clean EOF, and to actually
                // join (and so reap) that job now that it's genuinely done -- otherwise a
                // stream consumed this way (e.g. by `count`, via `Value::stream()`) never
                // triggers either, leaving the producer's job registered as live forever.
                recv(self.input.receiver) -> r => return match r {
                    Ok(row) => self.input.validate(row),
                    Err(err) => Err(self.input.resolve_end_of_stream_error(err.into())),
                },
                recv(self.control) -> msg => {
                    match msg {
                        Ok(StreamControlMessage::Terminate) => { return terminate();}
                        Ok(StreamControlMessage::Pause) => {
                            block_while_paused(&self.control, OnControlDisconnect::Terminate)?;
                        }
                        Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) => {}
                        Err(e) => {
                            return Err(e.into());
                        }
                    }
                }
            }
        }
    }

    fn read_timeout(&mut self, timeout: Duration) -> CrushResult<Row> {
        let mut sel = Select::new();
        let oper1 = sel.recv(&self.input.receiver);
        let oper2 = sel.recv(&self.control);

        let oper = sel.select_timeout(timeout.to_std()?);
        match oper {
            Err(e) => Err(e.into()),
            Ok(oper) => match oper.index() {
                // See read()'s own comment on why this goes through validate()/
                // resolve_end_of_stream_error() rather than a raw `Ok(...?)`.
                i if i == oper1 => match oper.recv(&self.input.receiver) {
                    Ok(row) => self.input.validate(row),
                    Err(err) => Err(self.input.resolve_end_of_stream_error(err.into())),
                },
                i if i == oper2 => terminate(),
                _ => unreachable!(),
            },
        }
    }

    fn types(&self) -> &[ColumnType] {
        self.input.types()
    }
}

/// Counts the values sent through a printer pipe and the values the
/// pretty-printer has finished printing, so a sender can wait for its output to
/// actually be on the screen (`ValueSender::printed_signal`).
///
/// The pipe is FIFO and every value is counted before it enters the channel, so
/// once `printed` reaches the `sent` count read *after* a value was sent, that
/// value is among those printed. Values other threads send meanwhile can only
/// make the wait longer, never shorter, and are finite.
#[derive(Default)]
pub struct PrintProgress {
    state: Mutex<PrintProgressState>,
}

#[derive(Default)]
struct PrintProgressState {
    sent: u64,
    printed: u64,
    waiters: Vec<(u64, Sender<()>)>,
}

impl PrintProgress {
    fn note_sent(&self) {
        self.state.lock().sent += 1;
    }

    /// Called by the pretty-printer once it has finished printing one value it
    /// took off the pipe (and for a value that never made it onto the pipe).
    pub fn note_printed(&self) {
        let mut state = self.state.lock();
        state.printed += 1;
        let printed = state.printed;
        state.waiters.retain(|(target, signal)| {
            if *target <= printed {
                let _ = signal.send(());
                false
            } else {
                true
            }
        });
    }

    fn printed_signal(&self) -> Receiver<()> {
        let (signal, done) = bounded(1);
        let mut state = self.state.lock();
        if state.printed >= state.sent {
            let _ = signal.send(());
        } else {
            let target = state.sent;
            state.waiters.push((target, signal));
        }
        done
    }
}

/**
A Sender/Receiver pair that is bounded to only one Value on the wire before blocking,
plus the `PrintProgress` the receiving pretty-printer reports to.
 */
pub fn printer_pipe() -> (ValueSender, ValueReceiver, Arc<PrintProgress>) {
    let progress = Arc::new(PrintProgress::default());
    let sender_progress = progress.clone();
    let (sender, receiver) = bounded_value_pipe(move |s| Printer(s, sender_progress), false);
    (sender, receiver, progress)
}

pub fn streams(signature: impl Into<Arc<[ColumnType]>>) -> CrushResult<(TableOutputStream, TableInputStream)> {
    streams_with_capacity(signature, 128)
}

/// `streams`, but with a zero-capacity (rendezvous) channel: a row is only ever
/// handed over to a reader already waiting for it. Used by pup's stream
/// demultiplexer (`serialization::stream_mux`), which buffers rows itself and uses
/// "a send would succeed right now" as its signal that someone is reading.
pub(crate) fn rendezvous_streams(signature: impl Into<Arc<[ColumnType]>>) -> CrushResult<(TableOutputStream, TableInputStream)> {
    streams_with_capacity(signature, 0)
}

fn streams_with_capacity(
    signature: impl Into<Arc<[ColumnType]>>,
    capacity: usize,
) -> CrushResult<(TableOutputStream, TableInputStream)> {
    let signature: Arc<[ColumnType]> = signature.into();
    let (output, input) = bounded(capacity);
    let mut seen = HashMap::new();

    for (idx, sig) in signature.iter().enumerate() {
        match seen.get(sig.name()) {
            Some(first_idx) => {
                return error(format!(
                    "Duplicate column name, column {} and column {} are both named `{}`", first_idx, idx, sig.name()));
            }
            None => {
                seen.insert(sig.name(), idx);
            },
        }
    }
    Ok((
        TableOutputStream {
            sender: output,
            types: signature.clone(),
            control: None,
        },
        TableInputStream {
            receiver: input,
            types: signature,
            id: StreamId::new(),
            producer: Arc::new(Mutex::new(None)),
            job_join: Arc::new(Mutex::new(None)),
        },
    ))
}

pub fn unlimited_streams(signature: impl Into<Arc<[ColumnType]>>) -> (TableOutputStream, TableInputStream) {
    let signature: Arc<[ColumnType]> = signature.into();
    let (output, input) = unbounded();
    (
        TableOutputStream {
            sender: output,
            types: signature.clone(),
            control: None,
        },
        TableInputStream {
            receiver: input,
            types: signature,
            id: StreamId::new(),
            producer: Arc::new(Mutex::new(None)),
            job_join: Arc::new(Mutex::new(None)),
        },
    )
}

/// A trait to allow reading from a TableInputStrem, a Table, a Dict, etc as a sequence of Row values.
pub trait TableStreamReader {
    fn read(&mut self) -> CrushResult<Row>;
    fn read_timeout(&mut self, timeout: Duration) -> CrushResult<Row>;
    fn types(&self) -> &[ColumnType];

    /// Read the next row, treating ordinary stream exhaustion as `Ok(None)` rather than
    /// an error.
    ///
    /// A disconnected/exhausted stream (`CrushError::is_disconnected()`) is the only
    /// outcome `read()` can produce that isn't either a row or a genuine error -- it's
    /// the normal way a stream signals "no more rows," whether that's because a
    /// materialized source (a `Table`, `Dict`, etc.) ran out of elements, or because a
    /// channel-backed stream's sender was dropped once its producer finished. Anything
    /// else `read()` returns -- an explicit `Terminate` interrupt, or a genuine data/
    /// validation error from `TableInputStream::recv()`'s schema check -- is a real
    /// condition the caller should see, not silently swallow. This is the replacement
    /// for the `while let Ok(row) = ... .read() { }` pattern used throughout the
    /// codebase, which conflates all three cases; use `while let Some(row) =
    /// ... .next_row()? { }` instead.
    fn next_row(&mut self) -> CrushResult<Option<Row>> {
        match self.read() {
            Ok(row) => Ok(Some(row)),
            Err(e) if e.is_disconnected() => Ok(None),
            Err(e) => Err(e),
        }
    }
}

impl TableStreamReader for TableInputStream {
    fn read(&mut self) -> Result<Row, CrushError> {
        self.recv()
    }

    fn read_timeout(&mut self, timeout: Duration) -> CrushResult<Row> {
        self.recv_timeout(timeout)
    }

    fn types(&self) -> &[ColumnType] {
        self.types()
    }
}

// `Value::TableInputStream` holds an `Arc<TableInputStream>` (see that type's own
// doc comment on why the whole stream, not just one field, is shared), so a stream
// read directly off a `Value` needs this impl -- trait-object coercion doesn't
// auto-deref through `Arc` the way a plain method call does. All of
// `TableInputStream`'s own read methods only need `&self` (the underlying crossbeam
// `Receiver` is itself safely shareable), so this never needs mutable access to the
// `Arc`'s contents, only to the `Arc` handle a caller holds.
impl TableStreamReader for Arc<TableInputStream> {
    fn read(&mut self) -> Result<Row, CrushError> {
        self.recv()
    }

    fn read_timeout(&mut self, timeout: Duration) -> CrushResult<Row> {
        self.recv_timeout(timeout)
    }

    fn types(&self) -> &[ColumnType] {
        // Not `self.types()` -- that resolves to *this* impl's own method (infinite
        // recursion), since it's a closer match than TableInputStream's inherent one.
        TableInputStream::types(self)
    }
}

impl Into<Value> for TableInputStream {
    fn into(self) -> Value {
        Value::TableInputStream(Arc::new(self))
    }
}

impl Into<Value> for TableOutputStream {
    fn into(self) -> Value {
        Value::TableOutputStream(Arc::new(self))
    }
}

pub type Stream = Box<dyn TableStreamReader + Send>;

#[cfg(test)]
mod tests {
    use super::*;

    // Documents a permanent, deliberate limitation this crate's own code has to route
    // around -- see `control`/`with_control`'s doc comments and stream::group's
    // spawn_control_fanout for the actual fix built on top of them. A plain
    // TableOutputStream::clone() is derived, so `control`'s Receiver gets cloned along
    // with everything else -- but a crossbeam Receiver clone is another handle onto the
    // *same* queue, not a broadcast subscription: a message sent once through the one
    // registered JobController is only ever delivered to whichever one clone's
    // `try_recv()`/`select!` claims it, never to every clone. This is why
    // $stream.group's worker pool (16 threads, all needing to react to the same job's
    // pause/terminate, all originally sharing a plain clone of one interruptible
    // TableOutputStream) could only ever pause/terminate one of its sixteen workers.
    //
    // Deliberately synchronous and deterministic, no threads or timing: calling
    // poll_control() on `output` first is what "whichever clone claims it first" means
    // here, so this doesn't need a race to demonstrate the behavior.
    #[test]
    fn plain_clone_of_an_interruptible_table_output_stream_does_not_broadcast_control() {
        let (output, controller) = unlimited_streams(vec![]).0.interruptible();
        let output2 = output.clone();

        controller.terminate().unwrap();

        let first_saw_terminate = output.poll_control().is_err();
        let second_saw_terminate = output2.poll_control().is_err();

        assert!(
            first_saw_terminate && !second_saw_terminate,
            "expected only the first clone polled to observe the one Terminate sent \
             (first={}, second={}) -- if this ever changes, TableOutputStream::clone() \
             itself must have started broadcasting control messages, which would make \
             stream::group's own fan-out workaround redundant (harmless, but worth \
             simplifying away) rather than necessary",
            first_saw_terminate,
            second_saw_terminate,
        );
    }

    /// A cell is stored in a column of a declared type, so a list is taken by the
    /// element type it declares: a `list $any` holding only integers isn't sent into a
    /// `list $integer` column (a string could be pushed onto it afterwards).
    #[test]
    fn a_row_stores_a_list_cell_by_its_declared_element_type() {
        use crate::lang::data::list::List;
        use crate::lang::value::ValueType;
        let integers = ValueType::list(ValueType::Integer);
        let (output, input) = unlimited_streams(vec![ColumnType::new("l", integers, "")]);
        let untyped = Value::List(Arc::new(List::new(ValueType::Any, [Value::Integer(1)])));
        let typed = Value::List(Arc::new(List::new(ValueType::Integer, [Value::Integer(1)])));
        output.send(Row::new(vec![untyped])).unwrap();
        output.send(Row::new(vec![typed])).unwrap();
        // Rows are checked as they are read.
        assert!(input.recv().is_err());
        assert!(input.recv().is_ok());
    }

    // Regression tests for recv_or_pause, the piece Job::eval uses to notice a job it's
    // waiting on getting paused (e.g. via Ctrl-Z) and stop blocking instead of leaving
    // the interactive session's main thread stuck until *something* resumes the job --
    // which the user has no way to ask for if that thread never returns to the prompt in
    // the first place. See Job::eval's own doc comment in job.rs for the full story.
    mod recv_or_pause_tests {
        use super::*;

        #[test]
        fn returns_the_value_when_it_arrives_before_any_control_message() {
            let (sender, receiver) = pipe();
            let (_control_sender, control_receiver) = unbounded();
            sender.send(Value::from(5)).unwrap();

            let result = receiver.recv_or_pause(&control_receiver).unwrap();
            assert!(matches!(result, Some(Value::Integer(5))));
        }

        #[test]
        fn returns_none_when_paused_before_any_value_arrives() {
            let (_sender, receiver) = pipe();
            let (control_sender, control_receiver) = unbounded();
            control_sender.send(StreamControlMessage::Pause).unwrap();

            let result = receiver.recv_or_pause(&control_receiver).unwrap();
            assert!(result.is_none());
        }

        #[test]
        fn the_receiver_is_still_usable_after_a_pause_is_observed() {
            let (sender, receiver) = pipe();
            let (control_sender, control_receiver) = unbounded();
            control_sender.send(StreamControlMessage::Pause).unwrap();
            assert!(receiver.recv_or_pause(&control_receiver).unwrap().is_none());

            // The real value can still be picked up later, e.g. by `fg` calling the
            // plain `recv()` on the same receiver once it's retrieved from the
            // background-job registry.
            sender.send(Value::from(7)).unwrap();
            assert!(matches!(receiver.recv().unwrap(), Value::Integer(7)));
        }

        #[test]
        fn resume_and_terminate_are_ignored_and_waiting_continues() {
            let (sender, receiver) = pipe();
            let (control_sender, control_receiver) = unbounded();
            // Neither of these should make recv_or_pause return early -- only Pause
            // does. Sent before the real value, then the real value, so a call that
            // incorrectly stopped on either of these would return the wrong thing (or
            // never see the value at all) instead of racing past them to it.
            control_sender.send(StreamControlMessage::Resume).unwrap();
            control_sender.send(StreamControlMessage::Terminate).unwrap();
            sender.send(Value::from(9)).unwrap();

            let result = receiver.recv_or_pause(&control_receiver).unwrap();
            assert!(matches!(result, Some(Value::Integer(9))));
        }

        // Regression tests for tests/fg_handles_second_pause.crush's own intermittent
        // failure: `fg` registers a fresh controller against a job that's still
        // `Paused` from an earlier pause, which replays that already-stale state to
        // the new controller (`JobHandle::register_command`), then immediately calls
        // `resume_foreground`, which broadcasts a real `ResumeForeground` to that same
        // controller right behind it -- both already queued before this call ever
        // looks at either. Reacting to the replayed `Pause` alone, without draining
        // what's already queued behind it, wrongly treated an already-resumed job as
        // still paused.
        #[test]
        fn a_resume_already_queued_behind_a_pause_cancels_it_and_waiting_continues() {
            let (sender, receiver) = pipe();
            let (control_sender, control_receiver) = unbounded();
            control_sender.send(StreamControlMessage::Pause).unwrap();
            control_sender.send(StreamControlMessage::ResumeForeground).unwrap();
            sender.send(Value::from(11)).unwrap();

            let result = receiver.recv_or_pause(&control_receiver).unwrap();
            assert!(matches!(result, Some(Value::Integer(11))));
        }

        #[test]
        fn a_pause_with_nothing_queued_behind_it_still_returns_none() {
            let (_sender, receiver) = pipe();
            let (control_sender, control_receiver) = unbounded();
            control_sender.send(StreamControlMessage::Pause).unwrap();

            let result = receiver.recv_or_pause(&control_receiver).unwrap();
            assert!(result.is_none());
        }

        #[test]
        fn a_pause_followed_by_another_pause_is_still_paused() {
            let (_sender, receiver) = pipe();
            let (control_sender, control_receiver) = unbounded();
            control_sender.send(StreamControlMessage::Pause).unwrap();
            control_sender.send(StreamControlMessage::Pause).unwrap();

            let result = receiver.recv_or_pause(&control_receiver).unwrap();
            assert!(result.is_none());
        }

        #[test]
        fn a_pause_resumed_then_paused_again_is_paused() {
            let (_sender, receiver) = pipe();
            let (control_sender, control_receiver) = unbounded();
            // Resumed, then genuinely paused again -- the net effect of everything
            // already queued is "paused", same as a single real Pause would be.
            control_sender.send(StreamControlMessage::Pause).unwrap();
            control_sender.send(StreamControlMessage::Resume).unwrap();
            control_sender.send(StreamControlMessage::Pause).unwrap();

            let result = receiver.recv_or_pause(&control_receiver).unwrap();
            assert!(result.is_none());
        }
    }

    /// The interactive shell's pretty-printer receives a value, then formats and
    /// prints it on its own thread. `printed_signal` must not fire until that thread
    /// says the value is printed -- the regression was the next prompt putting the
    /// terminal in raw mode while a large value was still being written.
    #[test]
    fn printed_signal_waits_for_the_value_to_be_printed() {
        let (sender, receiver, progress) = printer_pipe();
        let (printing_done_tx, printing_done_rx) = bounded::<()>(0);
        let printer = std::thread::spawn(move || {
            let _value = receiver.recv().unwrap();
            printing_done_rx.recv().unwrap();
            progress.note_printed();
        });
        sender.send(Value::from("a large value")).unwrap();
        let printed = sender.printed_signal().unwrap();
        assert!(
            printed.recv_timeout(std::time::Duration::from_millis(100)).is_err(),
            "signalled before the printer had printed the value"
        );
        printing_done_tx.send(()).unwrap();
        printed
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("not signalled after the value was printed");
        printer.join().unwrap();
    }

    #[test]
    fn printed_signal_fires_at_once_when_nothing_is_pending() {
        let (sender, _receiver, _progress) = printer_pipe();
        let printed = sender.printed_signal().unwrap();
        assert!(printed.try_recv().is_ok());
    }

    /// A send that fails (the printer is gone) must not leave a waiter hanging.
    #[test]
    fn printed_signal_does_not_wait_for_a_failed_send() {
        let (sender, receiver, _progress) = printer_pipe();
        drop(receiver);
        assert!(sender.send(Value::from("lost")).is_err());
        let printed = sender.printed_signal().unwrap();
        assert!(printed.try_recv().is_ok());
    }

    #[test]
    fn only_the_printer_pipe_has_a_printed_signal() {
        let (sender, _receiver) = pipe();
        assert!(sender.printed_signal().is_none());
    }
}
