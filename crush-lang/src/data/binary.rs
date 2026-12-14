use crate::lang::errors::{CrushError, CrushResult, terminate};
use crate::lang::job_control::{OnControlDisconnect, StreamControlMessage, block_while_paused};
use crate::lang::pipe::StreamId;
use crate::lang::state::handles::JobHandle;
use crate::lang::threads::{ThreadHandle, ThreadStore};
use crossbeam::channel::{Receiver, Sender, bounded};
use crossbeam::select;
use std::cmp::min;
use std::collections::VecDeque;
use std::fmt::{Debug, Formatter};
use std::fs::File;
use std::io::{Error, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use parking_lot::Mutex;

struct ChannelReader {
    receiver: Receiver<Box<[u8]>>,
    buff: Option<Box<[u8]>>,
    /// The job (if any) still responsible for producing these bytes, tagged by
    /// `GlobalState::recv_job_result` when it hands back a `Value::BinaryInputStream`
    /// without waiting for that job to fully finish first. Checked once the channel
    /// disconnects -- see `read`'s own comment, and `TableInputStream`'s `producer`
    /// field doc comment (in `crate::lang::pipe`) for why this holds a full, cloned
    /// `JobHandle` rather than just its `JobId` -- a bare id can be recycled and
    /// reassigned to an unrelated later job the moment nothing else references it.
    ///
    /// Shared (`Arc<Mutex<...>>`), not a plain field, for the same reason
    /// `TableInputStream::producer` (in `crate::lang::pipe`) is: `clone()` below can
    /// produce another `ChannelReader` reading the same underlying bytes, and every
    /// clone must see the tag cleared once any one of them resolves it -- otherwise a
    /// clone that's never read again (e.g. a script variable still holding the original
    /// `Value::BinaryInputStream`) keeps its own copy of the `JobHandle` alive forever,
    /// even after another clone has fully, successfully drained the same bytes.
    ///
    /// The `Vec<ThreadHandle>` alongside `JobHandle`/`ThreadStore` protects this job's
    /// own threads from `ThreadStore::reap`'s unscoped sweep for as long as this reader
    /// exists -- see that type's own doc comment, and `TableInputStream::producer`'s.
    ///
    /// A boxed closure, not the tuple this used to be directly -- see
    /// `TableInputStream::producer`'s own doc comment (`crate::lang::pipe`) for why,
    /// the exact same reasoning applies here via `set_producer`/`set_producer_job`.
    producer: Arc<Mutex<Option<Box<dyn FnOnce() -> CrushResult<()> + Send>>>>,
    /// A second, independent slot alongside `producer` for `set_producer_job`'s own
    /// "join this job's long-lived threads" closure -- see
    /// `TableInputStream::job_join`'s own doc comment (`crate::lang::pipe`) for why
    /// this can't just reuse `producer`'s slot.
    job_join: Arc<Mutex<Option<Box<dyn FnOnce() -> CrushResult<()> + Send>>>>,
    /// The job-control channel registered via `register_control`, if any -- see that
    /// method's own doc comment. `None` (the default) means a blocked `read()` behaves
    /// exactly as before: no control message can ever interrupt it.
    control: Option<Receiver<StreamControlMessage>>,
    /// Shared by every clone: they all read from the same channel, so they are one
    /// stream -- see `BinaryReader::id`.
    id: StreamId,
}

impl Debug for ChannelReader {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), std::fmt::Error> {
        f.write_str("<channel reader>") //.map_err(|e| std::fmt::Error::default())
    }
}

/// The two ways `ChannelReader::recv_next` can fail to produce a chunk of bytes.
enum RecvFailure {
    /// The data channel itself disconnected -- ordinary end of stream, or the producer
    /// failed; `read`'s own caller resolves which via the `producer` tag.
    Disconnected,
    /// A real, unrecoverable error: a `Terminate` control message, or (mirroring
    /// `TableOutputStream::send`'s identical choice) the control channel itself
    /// unexpectedly disconnecting. Smuggled through the `io::Error` this ultimately
    /// becomes -- see `read`'s own comment on why, and `CrushError`'s
    /// `From<std::io::Error>` for the matching unwrap.
    Interrupted(CrushError),
}

impl BinaryReader for ChannelReader {
    fn clone(&self) -> Box<dyn BinaryReader + Send + Sync> {
        Box::from(ChannelReader {
            receiver: self.receiver.clone(),
            buff: None,
            producer: self.producer.clone(),
            job_join: self.job_join.clone(),
            control: self.control.clone(),
            id: self.id,
        })
    }

    fn id(&self) -> StreamId {
        self.id
    }

    fn set_producer_job(&mut self, job: JobHandle, threads: ThreadStore, handles: Vec<ThreadHandle>) {
        // Goes in `job_join`, never `producer` -- see
        // `TableInputStream::job_join`'s own field doc comment (`crate::lang::pipe`).
        *self.job_join.lock() = Some(Box::new(move || {
            let _handles = handles;
            threads.join_job(job.id())
        }));
    }

    fn set_producer(&mut self, resolve: Box<dyn FnOnce() -> CrushResult<()> + Send>) {
        *self.producer.lock() = Some(resolve);
    }

    fn register_control(&mut self, control: Receiver<StreamControlMessage>) {
        self.control = Some(control);
    }
}

impl ChannelReader {
    /// Blocks for the next chunk of bytes, racing against `self.control` (if any) the
    /// same way `TableOutputStream::send`/`InterruptibleTableInputStream::read` already
    /// race their own data channel against a control one: `Pause` blocks right here,
    /// looping on the control channel alone, until `Resume` or `Terminate` arrives;
    /// `Terminate` ends the read now instead of leaving it blocked forever on a producer
    /// that may never send anything.
    fn recv_next(&self) -> Result<Box<[u8]>, RecvFailure> {
        let Some(control) = &self.control else {
            return self.receiver.recv().map_err(|_| RecvFailure::Disconnected);
        };
        select! {
            recv(self.receiver) -> r => r.map_err(|_| RecvFailure::Disconnected),
            recv(control) -> msg => match msg {
                Ok(StreamControlMessage::Terminate) => Err(RecvFailure::Interrupted(terminate::<()>().unwrap_err())),
                Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) => self.recv_next(),
                Ok(StreamControlMessage::Pause) => {
                    block_while_paused(control, OnControlDisconnect::Propagate)
                        .map_err(RecvFailure::Interrupted)?;
                    self.recv_next()
                }
                Err(e) => Err(RecvFailure::Interrupted(e.into())),
            },
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, mut dst: &mut [u8]) -> Result<usize, Error> {
        match &self.buff {
            None => match self.recv_next() {
                Ok(b) => {
                    if b.len() == 0 {
                        self.read(dst)
                    } else {
                        self.buff = Some(b);
                        self.read(dst)
                    }
                }

                // A disconnected channel looks identical whether the producer finished
                // cleanly or failed partway through, after already having handed back
                // this reader (see GlobalState::recv_job_result's doc comment for why
                // that handoff can happen before the producer is actually done). If
                // tagged with the job still producing it, join every thread under that
                // job now -- by construction the channel only disconnects once they've
                // all actually exited, so this never blocks on anything that isn't
                // already finished -- and, if a real error turns up, smuggle it through
                // as an io::Error rather than reporting clean EOF (see this file's own
                // `Read` impl callers and CrushError's `From<std::io::Error>`, which
                // unwraps it back out). The tag is taken (cleared), not just read, so
                // every clone of this reader sees it resolved afterward too -- see the
                // `producer` field's own doc comment for why that sharing is essential.
                Err(RecvFailure::Disconnected) => {
                    // Both slots are resolved, unconditionally -- `job_join` must
                    // run its own join whether or not `producer` already reported
                    // a real error, not only when it didn't. `producer`'s result
                    // wins when both report one -- see `TableInputStream`'s
                    // identical `resolve_end_of_stream_error` for the full
                    // reasoning (`crate::lang::pipe`).
                    let producer_err = self.producer.lock().take().and_then(|resolve| resolve().err());
                    let job_join_err = self.job_join.lock().take().and_then(|resolve| resolve().err());
                    match producer_err.or(job_join_err) {
                        Some(real_err) => Err(Error::other(real_err)),
                        None => Ok(0),
                    }
                }

                // A `Terminate` control message (or, matching `TableOutputStream::send`'s
                // own choice, an unexpectedly disconnected control channel) -- smuggled
                // through as an io::Error the same way a real producer error already is,
                // just above.
                Err(RecvFailure::Interrupted(e)) => Err(Error::other(e)),
            },
            Some(src) => {
                if dst.len() >= src.len() {
                    let res = src.len();
                    dst.write_all(src)?;
                    self.buff = None;
                    Ok(res)
                } else {
                    let written = dst.write(src)?;
                    self.buff = Some(Box::from(&src[written..]));
                    Ok(written)
                }
            }
        }
    }
}

struct ChannelWriter {
    sender: Sender<Box<[u8]>>,
    /// See `BinaryWriter::register_control`'s doc comment.
    control: Option<Receiver<StreamControlMessage>>,
}

/// The error `ChannelWriter::write` returns once its reader is gone: a `BrokenPipe`,
/// so a writer that checks the kind (pup's, see `serialization::stream_mux`) stops
/// cleanly the same way it does for a real pipe, carrying the channel's own
/// `SendError`, so one converted back into a `CrushError` with `?` (see
/// `From<std::io::Error> for CrushError`) is the same benign "nobody downstream is
/// listening" error a table stream's own send gives (`CrushError::is_send_disconnected`).
fn reader_gone(e: crossbeam::channel::SendError<Box<[u8]>>) -> Error {
    Error::new(std::io::ErrorKind::BrokenPipe, CrushError::from(e))
}

impl Write for ChannelWriter {
    fn write(&mut self, buf: &[u8]) -> Result<usize, Error> {
        let Some(control) = &self.control else {
            return match self.sender.send(buf.into()) {
                Ok(()) => Ok(buf.len()),
                Err(e) => Err(reader_gone(e)),
            };
        };
        // Races the (possibly blocking, on a full bounded(32) channel) send against
        // `control`, the same way TableOutputStream::send already races its own send --
        // Pause blocks right here, looping on the control channel alone, until Resume or
        // Terminate; Resume/a post-Pause Resume retries the whole write via a recursive
        // call rather than a manual loop, so `buf` (never consumed unless the send arm
        // itself is actually chosen) is simply reused as-is. A disconnected *data*
        // channel -- a downstream reader that stopped reading early -- is reported, not
        // ignored: see `reader_gone`. Ignoring it made every write "succeed" instantly
        // forever, so a writer fed an unbounded input never finished
        // (tests/binary_writer_stops_when_reader_is_gone.crush).
        select! {
            send(self.sender, buf.into()) -> res => match res {
                Ok(()) => Ok(buf.len()),
                Err(e) => Err(reader_gone(e)),
            },
            recv(control) -> msg => match msg {
                Ok(StreamControlMessage::Terminate) => Err(Error::other(terminate::<()>().unwrap_err())),
                Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) => self.write(buf),
                Ok(StreamControlMessage::Pause) => {
                    block_while_paused(control, OnControlDisconnect::Propagate).map_err(Error::other)?;
                    self.write(buf)
                }
                Err(e) => Err(Error::other(CrushError::from(e))),
            },
        }
    }

    fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}

/// A writer that can be handed back as a binary_stream's producer, with an optional
/// job-control hookup -- the writer-side counterpart of `BinaryReader`. Every existing
/// caller of `binary_channel`/`files::writer` used to get a plain `Box<dyn Write>`; this
/// narrow, `Write`-extending trait lets a channel-backed writer additionally respond to
/// `pause`/`terminate` without changing how any of those callers use it (all
/// the `Write` methods stay directly callable through the supertrait bound).
pub trait BinaryWriter: Write + Send {
    /// Registers the job-control channel a paused/terminated job's `pause`/
    /// `terminate` sends `StreamControlMessage`s through, so a `write()` blocked
    /// because nothing is draining this writer's channel can be interrupted instead of
    /// hanging forever -- see `BinaryReader::register_control`'s identical doc comment
    /// for the read-side counterpart. A plain file has no reader to wait on and just
    /// ignores this.
    fn register_control(&mut self, _control: Receiver<StreamControlMessage>) {}
}

impl BinaryWriter for ChannelWriter {
    fn register_control(&mut self, control: Receiver<StreamControlMessage>) {
        self.control = Some(control);
    }
}

impl BinaryWriter for File {}

pub trait BinaryReader: Read + Debug + Send + Sync {
    fn clone(&self) -> Box<dyn BinaryReader + Send + Sync>;

    /// Tags this reader with the job still producing its bytes, so that once its
    /// underlying source disconnects, a real trailing error can be recovered instead of
    /// silently being reported as clean EOF -- see `ChannelReader`'s own `Read` impl.
    /// Most readers (a plain file, an in-memory buffer, ...) have no such notion of an
    /// in-flight producer and just ignore this.
    fn set_producer_job(&mut self, _job: JobHandle, _threads: ThreadStore, _handles: Vec<ThreadHandle>) {}

    /// Lower-level than `set_producer_job`: tags this reader with an arbitrary
    /// closure, run at most once, the first time a real disconnection is resolved --
    /// `set_producer_job` is just this with the common "join a real crush job" closure
    /// already built in. `serialization::deserialize_reader`'s own background reader
    /// thread (see that function's own doc comment) uses this directly: it isn't a
    /// tracked crush job at all, just a plain spawned thread, but still needs the exact
    /// same "recover the real trailing error instead of a bare disconnection"
    /// treatment. A boxed closure, not `impl FnOnce`, since this trait is used as a
    /// `dyn` object -- a generic method isn't callable through one.
    fn set_producer(&mut self, _resolve: Box<dyn FnOnce() -> CrushResult<()> + Send>) {}

    /// Registers the job-control channel a paused/terminated job's `pause`/
    /// `terminate` sends `StreamControlMessage`s through, so a `read()` blocked
    /// waiting on this reader's own producer can be interrupted instead of hanging
    /// forever -- mirrors `TableOutputStream`'s existing `control` field and
    /// `InterruptibleTableInputStream`'s existing `select!` against it. Most readers (a
    /// plain file, an in-memory buffer, ...) can never block waiting on a producer in
    /// the first place and just ignore this; only a channel-backed reader needs it.
    fn register_control(&mut self, _control: Receiver<StreamControlMessage>) {}

    /// This reader's own `StreamId` (see `crate::lang::pipe`'s own doc comment),
    /// used the same way `TableInputStream::id` is: `Job::eval` registers interest
    /// in a bare top-level `BinaryInputStream` result's own completion, keyed by
    /// this, before handing it to the printer. Unlike a table stream, nothing here
    /// has anywhere of its own to store a stable id -- `BinaryInputStream` is just
    /// a type alias for `Box<dyn BinaryReader + Send + Sync>`, not a wrapper struct
    /// with fields of its own -- so the default returns a fresh, never-reused id
    /// every call; harmless, since nothing ever registers interest in it (a
    /// reader whose id nobody asked about is never looked up in
    /// `GlobalState`'s own listener map). `identify` (below) -- which
    /// `Job::eval` uses to wrap a reader right before registering and sending it
    /// -- gives a reader a real, stable id.
    ///
    /// So does every reader whose clones share one cursor (a channel, a dup'd fd):
    /// such clones are one stream, read once between them, and must report the same
    /// id -- pup relies on that to send a stream referred to twice in a value once,
    /// rather than as two streams racing each other for its bytes (see
    /// `serialization::stream_mux::serialize_stream_ref`). Only a reader whose
    /// clones are independent copies (`BinaryVecReader`) may keep this default.
    fn id(&self) -> StreamId {
        StreamId::new()
    }
}

/// Wraps `inner` with a stable `StreamId` `id()` can report -- see
/// `BinaryReader::id`'s own doc comment for why this indirection exists instead
/// of a field on every implementor. Delegates everything else straight through.
struct IdentifiedReader {
    id: StreamId,
    inner: Box<dyn BinaryReader + Send + Sync>,
}

/// Wraps `reader` so its `id()` reports a real, stable id instead of the
/// trait's own default (a fresh one every call) -- `Job::eval` calls this on a
/// bare top-level `BinaryInputStream` result right before registering that id
/// with `GlobalState` and sending the wrapped reader onward, so the printer can
/// later recover the same id from the same value to resolve that registration.
pub fn identify(reader: Box<dyn BinaryReader + Send + Sync>) -> Box<dyn BinaryReader + Send + Sync> {
    // The reader's own id if it has a stable one, so the wrapper and any clone of
    // the bare reader still count as the same stream (see `BinaryReader::id`).
    Box::new(IdentifiedReader {
        id: reader.id(),
        inner: reader,
    })
}

impl Debug for IdentifiedReader {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), std::fmt::Error> {
        self.inner.fmt(f)
    }
}

impl Read for IdentifiedReader {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        self.inner.read(buf)
    }
}

impl BinaryReader for IdentifiedReader {
    fn clone(&self) -> Box<dyn BinaryReader + Send + Sync> {
        Box::new(IdentifiedReader {
            id: self.id,
            inner: self.inner.clone(),
        })
    }

    fn set_producer_job(&mut self, job: JobHandle, threads: ThreadStore, handles: Vec<ThreadHandle>) {
        self.inner.set_producer_job(job, threads, handles);
    }

    fn set_producer(&mut self, resolve: Box<dyn FnOnce() -> CrushResult<()> + Send>) {
        self.inner.set_producer(resolve);
    }

    fn register_control(&mut self, control: Receiver<StreamControlMessage>) {
        self.inner.register_control(control);
    }

    fn id(&self) -> StreamId {
        self.id
    }
}

pub struct FileReader {
    file: File,
    /// Shared by every clone: a clone dups the fd, sharing its file offset, so they
    /// are one stream -- see `BinaryReader::id`.
    id: StreamId,
}

impl FileReader {
    pub fn new(file: File) -> FileReader {
        FileReader { file, id: StreamId::new() }
    }
}

impl Debug for FileReader {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), std::fmt::Error> {
        f.write_str("<file reader>")
    }
}

impl Read for FileReader {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        self.file.read(buf)
    }
}

impl BinaryReader for FileReader {
    fn clone(&self) -> Box<dyn BinaryReader + Send + Sync> {
        Box::from(FileReader {
            file: self.file.try_clone().unwrap(),
            id: self.id,
        })
    }

    fn id(&self) -> StreamId {
        self.id
    }
}

impl dyn BinaryReader {
    pub fn paths(mut files: Vec<PathBuf>) -> CrushResult<Box<dyn BinaryReader + Send + Sync>> {
        if files.len() == 1 {
            Ok(Box::from(FileReader::new(File::open(files.remove(0))?)))
        } else {
            let mut readers: Vec<Box<dyn BinaryReader + Send + Sync>> = Vec::new();

            for p in files.drain(..) {
                let f = Box::from(FileReader::new(File::open(p)?));
                readers.push(f);
            }
            Ok(Box::from(MultiReader::new(VecDeque::from(readers))))
        }
    }

    pub fn vec(bytes: &[u8]) -> Box<dyn BinaryReader + Send + Sync> {
        Box::from(BinaryVecReader {
            vec: Vec::from(bytes),
            offset: 0,
        })
    }
}

pub fn binary_channel() -> (Box<dyn BinaryWriter>, Box<dyn BinaryReader + Send + Sync>) {
    let (s, r) = bounded(32);
    (
        Box::from(ChannelWriter { sender: s, control: None }),
        Box::from(ChannelReader {
            receiver: r,
            buff: None,
            producer: Arc::new(Mutex::new(None)),
            job_join: Arc::new(Mutex::new(None)),
            control: None,
            id: StreamId::new(),
        }),
    )
}

/// Like `binary_channel`, but with a zero-capacity (rendezvous) channel, handing
/// back its raw sending half instead of a `BinaryWriter` -- for pup's stream
/// demultiplexer (`serialization::stream_mux`), which buffers chunks itself, uses
/// "a send would succeed right now" as its signal that someone is reading, and
/// (unlike `ChannelWriter`, which ignores it) needs to see a reader that is gone.
pub(crate) fn binary_channel_raw() -> (Sender<Box<[u8]>>, Box<dyn BinaryReader + Send + Sync>) {
    let (s, r) = bounded(0);
    (
        s,
        Box::from(ChannelReader {
            receiver: r,
            buff: None,
            producer: Arc::new(Mutex::new(None)),
            job_join: Arc::new(Mutex::new(None)),
            control: None,
            id: StreamId::new(),
        }),
    )
}

pub(crate) struct MultiReader {
    readers: VecDeque<Box<dyn BinaryReader + Send + Sync>>,
    /// Shared by every clone, whose readers share their cursors with this one's.
    id: StreamId,
}

impl MultiReader {
    pub fn new(readers: VecDeque<Box<dyn BinaryReader + Send + Sync>>) -> MultiReader {
        MultiReader { readers, id: StreamId::new() }
    }
}

impl BinaryReader for MultiReader {
    fn clone(&self) -> Box<dyn BinaryReader + Send + Sync> {
        let vec = self
            .readers
            .iter()
            .map(|r| r.as_ref().clone())
            .collect::<Vec<Box<dyn BinaryReader + Send + Sync>>>();
        Box::from(MultiReader {
            readers: VecDeque::from(vec),
            id: self.id,
        })
    }

    fn id(&self) -> StreamId {
        self.id
    }
}

impl Read for MultiReader {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        if self.readers.len() == 0 {
            return Ok(0);
        }
        match self.readers[0].read(buf) {
            Ok(0) => {
                self.readers.pop_front();
                self.read(buf)
            }
            Ok(s) => Ok(s),
            Err(e) => Err(e),
        }
    }
}

impl Debug for MultiReader {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), std::fmt::Error> {
        f.write_str("<multi reader>") //.map_err(|e| std::fmt::Error::default())
    }
}

struct BinaryVecReader {
    vec: Vec<u8>,
    offset: usize,
}

impl BinaryReader for BinaryVecReader {
    fn clone(&self) -> Box<dyn BinaryReader + Send + Sync> {
        Box::new(BinaryVecReader {
            vec: self.vec.clone(),
            offset: 0,
        })
    }
}

impl Read for BinaryVecReader {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        let len = min(buf.len(), self.vec.len() - self.offset);
        buf[0..len].copy_from_slice(&self.vec[self.offset..self.offset + len]);
        self.offset += len;
        Ok(len)
    }
}

impl Debug for BinaryVecReader {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), std::fmt::Error> {
        f.write_str("<vec reader>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossbeam::channel::unbounded;
    use std::time::Duration;

    // A blocked ChannelReader::read() must respect a Terminate control message the way
    // TableOutputStream::send/InterruptibleTableInputStream::read already do -- otherwise
    // a job stuck reading a binary_stream whose producer never sends anything (or hangs)
    // can never be interrupted via terminate, only killed at the process level.
    // Run on a background thread with a bounded wait, not directly: a real hang here
    // must fail this test with a clear message, not hang the whole test binary.
    #[test]
    fn channel_reader_read_is_interrupted_by_terminate() {
        let (_writer, mut reader) = binary_channel();
        // Never write anything to _writer -- reader.read() would block on the channel
        // forever without a working control message.
        let (control_sender, control_receiver) = unbounded();
        reader.register_control(control_receiver);

        let (done_tx, done_rx) = crossbeam::channel::bounded(1);
        std::thread::spawn(move || {
            let mut buf = [0u8; 16];
            let result = reader.read(&mut buf);
            let _ = done_tx.send(result.is_err());
        });

        // Give the spawned thread a moment to actually reach the blocking recv().
        std::thread::sleep(Duration::from_millis(100));
        control_sender.send(StreamControlMessage::Terminate).expect(
            "control_receiver was already dropped -- register_control() isn't keeping it alive",
        );

        match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(was_err) => assert!(
                was_err,
                "a read() interrupted by Terminate should return an error, not Ok"
            ),
            Err(_) => panic!(
                "ChannelReader::read() did not respect a Terminate control message within 5s -- it's still blocked on the channel"
            ),
        }
    }

    // Writer-side counterpart of the read test above: a ChannelWriter::write() blocked
    // because nothing is draining the (bounded) channel must also respect Terminate,
    // not just hang until the process is killed. Fill the channel's own bounded(32)
    // capacity first so the write under test is provably blocked on backpressure, not
    // merely slow.
    #[test]
    fn channel_writer_write_is_interrupted_by_terminate() {
        let (sender, _receiver) = bounded(32);
        let mut writer = ChannelWriter { sender: sender.clone(), control: None };
        for _ in 0..32 {
            sender.send(Box::from([0u8])).expect("failed to pre-fill the bounded channel");
        }
        // _receiver is kept alive (never dropped) but never drained, so the 33rd send
        // below genuinely blocks on backpressure rather than on a disconnected channel.

        let (control_sender, control_receiver) = unbounded();
        writer.register_control(control_receiver);

        let (done_tx, done_rx) = crossbeam::channel::bounded(1);
        std::thread::spawn(move || {
            let result = writer.write(&[0u8]);
            let _ = done_tx.send(result.is_err());
        });

        // Give the spawned thread a moment to actually reach the blocking send().
        std::thread::sleep(Duration::from_millis(100));
        control_sender.send(StreamControlMessage::Terminate).expect(
            "control_receiver was already dropped -- register_control() isn't keeping it alive",
        );

        match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(was_err) => assert!(
                was_err,
                "a write() interrupted by Terminate should return an error, not Ok"
            ),
            Err(_) => panic!(
                "ChannelWriter::write() did not respect a Terminate control message within 5s -- it's still blocked on the channel"
            ),
        }
    }
}
