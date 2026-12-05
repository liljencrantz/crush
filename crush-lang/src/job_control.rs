use crate::lang::errors::{CrushResult, terminate};
use crate::lang::state::contexts::CommandContext;
use crossbeam::channel::{Receiver, Sender, unbounded};
use crossbeam::select;
use itertools::Either;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A synthetic, crush-owned identifier for one `ThreadStore::spawn` call -- not a
/// real OS thread id. `ThreadStore`'s thread pool (see that module's own doc
/// comment) means `spawn` must return before any worker thread has necessarily
/// picked the task up yet, so there's no real `std::thread::ThreadId` available to
/// report synchronously at that point; generating one here instead (a plain atomic
/// counter) means every call gets an id immediately, with no risk of two different
/// tasks ever sharing one. That uniqueness is load-bearing, not cosmetic:
/// `mark_orphaned`/`join_one`/`reap`/`thread_ids_for_job` all look a `ThreadData`
/// entry up *by* this id, so two tasks sharing one would make those calls target
/// whichever entry happens to match first -- confirmed directly, an earlier version
/// used the *calling* thread's own id as a stand-in, and multiple tasks spawned
/// from the same caller (e.g. `group`'s own 16 worker threads, all spawned from
/// `group`'s own single dispatching thread) collided, breaking a wide swath of
/// job-control tests that key off exactly those lookups.
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug)]
pub struct TaskId(u64);

static NEXT_TASK_ID: AtomicU64 = AtomicU64::new(0);

impl TaskId {
    pub fn new() -> TaskId {
        TaskId(NEXT_TASK_ID.fetch_add(1, Ordering::SeqCst))
    }
}

pub trait JobControl {
    fn terminate(&self) -> CrushResult<()>;
    fn pause(&self) -> CrushResult<()>;
    fn resume(&self) -> CrushResult<()>;
    /// Like `resume`, but specifically because the job is being brought into the
    /// foreground (`fg`), as opposed to just being unpaused in place (`bg`,
    /// `resume`). `cmd`'s own controller (see cmd.rs) is the only implementor
    /// that currently treats this differently from a plain `resume`: it also hands the
    /// real controlling terminal back to an external command that wants it, which a
    /// plain background resume must not do (that would just make the command fight
    /// crush's own prompt for the terminal again, exactly backwards for `bg`).
    fn resume_foreground(&self) -> CrushResult<()>;
}

/// `Arc`, not `Box`: a job's state-changing calls (`terminate`/`pause`/`resume`/
/// `resume_foreground`) need to notify every registered controller for a job *without*
/// holding that job's own state lock while doing so -- a controller's method can block
/// (e.g. `ChannelBasedController` sending into a bounded channel nobody is draining
/// yet), and holding the lock through that block would stop every other, unrelated
/// caller needing the same lock (e.g. a sibling command just registering its own
/// controller) dead until the block resolves, which can be never. `Arc` lets the lock
/// holder clone out exactly the controllers it needs to call, drop the lock, and only
/// then make the (possibly blocking) calls -- see `JobHandle::register_command` and
/// `JobControlData::terminate`/`pause`/`resume`/`resume_foreground`.
pub type JobController = Arc<dyn JobControl + Send + Sync>;

pub struct ChannelBasedController(Sender<StreamControlMessage>);

impl ChannelBasedController {
    pub fn new(sender: Sender<StreamControlMessage>) -> Self {
        ChannelBasedController(sender)
    }
}

impl JobControl for ChannelBasedController {
    fn terminate(&self) -> CrushResult<()> {
        Ok(self.0.send(StreamControlMessage::Terminate)?)
    }

    fn pause(&self) -> CrushResult<()> {
        Ok(self.0.send(StreamControlMessage::Pause)?)
    }

    fn resume(&self) -> CrushResult<()> {
        Ok(self.0.send(StreamControlMessage::Resume)?)
    }

    fn resume_foreground(&self) -> CrushResult<()> {
        Ok(self.0.send(StreamControlMessage::ResumeForeground)?)
    }
}

/// Creates a fresh job-control channel plus its `JobController` handle -- the
/// "new control channel + controller" boilerplate shared by every call site that
/// wires one up for something new (an interruptible stream, a background job's own
/// command handle): an `unbounded()` channel, with the sending half wrapped in a
/// `ChannelBasedController` and the receiving half handed back directly for
/// whatever will poll/select on it.
pub fn new_controller() -> (Receiver<StreamControlMessage>, JobController) {
    let (control_sender, control_receiver) = unbounded();
    (
        control_receiver,
        Arc::from(ChannelBasedController::new(control_sender)),
    )
}

#[derive(Clone, Copy)]
pub enum StreamControlMessage {
    Terminate,
    Pause,
    Resume,
    /// See `JobControl::resume_foreground`.
    ResumeForeground,
}

/// What `block_while_paused` should do if `control` itself disconnects while it's
/// blocked waiting out a `Pause` -- a parameter rather than one hardcoded choice
/// because the existing call sites this replaces genuinely disagreed on it, each
/// deliberately (see e.g. `data/binary.rs`'s own `RecvFailure::Interrupted` doc
/// comment, which explicitly mirrors `TableOutputStream::send`'s choice to
/// propagate, and `pipe.rs`'s `InterruptibleTableInputStream::read`/`job.rs`'s
/// `wait_for_stream`, which both treat it as a `Terminate` instead): something
/// actively *producing*/*sending* data treats an unexpectedly disconnected control
/// channel as a genuine anomaly worth surfacing, while something *waiting*/
/// *reading* treats the whole job (and so its control channel) disappearing out
/// from under it as just as good a reason to stop waiting as an explicit
/// `Terminate` would have been.
#[derive(Clone, Copy)]
pub enum OnControlDisconnect {
    /// Propagate the disconnection as an ordinary error.
    Propagate,
    /// Treat the disconnection exactly like an explicit `Terminate` message.
    Terminate,
}

/// Blocks the calling thread until `control` reports `Resume`/`ResumeForeground`,
/// after a `Pause` has already been seen -- the shared body of every "stuck
/// mid-`Pause`, waiting for the next real message" loop in this codebase
/// (`TableOutputStream::send`/`TableOutputStream::poll_control` and
/// `InterruptibleTableInputStream::read` in `pipe.rs`, `job.rs`'s own
/// `wait_for_stream`, and `ChannelReader::recv_next`/`ChannelWriter::write` in
/// `data/binary.rs`). A `Terminate` seen while still paused always ends the wait
/// with `terminate()`, regardless of `on_disconnect` -- that parameter only
/// governs what happens if `control` disconnects instead (see its own doc
/// comment).
pub fn block_while_paused(
    control: &Receiver<StreamControlMessage>,
    on_disconnect: OnControlDisconnect,
) -> CrushResult<()> {
    loop {
        match control.recv() {
            Ok(StreamControlMessage::Terminate) => return terminate(),
            Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) => {
                return Ok(());
            }
            Ok(StreamControlMessage::Pause) => {}
            Err(err) => {
                return match on_disconnect {
                    OnControlDisconnect::Propagate => Err(err.into()),
                    OnControlDisconnect::Terminate => terminate(),
                };
            }
        }
    }
}

pub struct InterruptibleJoinHandle<T> {
    result_receiver: Receiver<T>,
    control_receiver: Receiver<StreamControlMessage>,
    id: TaskId,
    name: Option<String>,
}

impl<T> InterruptibleJoinHandle<T> {
    pub fn new(
        id: TaskId,
        name: Option<&str>,
        result_receiver: Receiver<T>,
        control_receiver: Receiver<StreamControlMessage>,
    ) -> Self {
        InterruptibleJoinHandle {
            id,
            name: name.map(|x| x.to_string()),
            result_receiver,
            control_receiver,
        }
    }

    pub fn id(&self) -> TaskId {
        self.id
    }

    pub fn name(&self) -> &Option<String> {
        &self.name
    }

    /// Blocks until either the thread's own real result is available, or a control
    /// message (e.g. a stray `Pause` broadcast to every job's threads, this one
    /// included, even though nothing here ever actually reads its own copy of that
    /// channel) shows up first.
    ///
    /// Checks `result_receiver` with a non-blocking `try_recv` both *before* racing the
    /// two in `select!` and *again* immediately after `select!` picks the control
    /// channel, deliberately breaking the tie in the result's favor -- crossbeam's
    /// `select!` picks fairly/arbitrarily among whichever channels are *already* ready,
    /// with no notion of one being more "current" than the other, and that's true not
    /// just at the instant this is called but at the instant it wakes, too: the result
    /// can land microseconds after the control message under real scheduling
    /// contention, won by `select!` anyway before this gets to look again. By the time
    /// this is called (via `ThreadStore::reap`, well after the thread actually
    /// finished, or via `join_one` racing a job-wide broadcast against a thread that's
    /// *about* to finish), `control_receiver` can easily already hold a stale message
    /// from some earlier `pause`/`terminate` broadcast that was sent to this thread's
    /// own control channel along with everyone else's but was simply never consumed by
    /// anything -- and `result_receiver` can *simultaneously or momentarily later*
    /// already hold the thread's genuine, final result. Racing the two blind lets
    /// `select!` return that stale message instead of the real result about as often as
    /// not: `join_one` (see threads.rs) treats `Either::Right(Pause)` as "still
    /// legitimately running, just paused, put it back," permanently re-registering an
    /// already-finished thread -- observed directly as a `cmd`-spawned job that had
    /// ever been `pause`d never getting reaped after being `terminate`d, which is what
    /// made `exit --force`'s own "keep terminating until jobs is empty" loop spin for
    /// its full timeout and report "Failed to terminate jobs." even though the job's
    /// external process was already long dead. `try_join`, just below, already gets
    /// this ordering right -- this brings `join` in line with it.
    pub fn join(&self) -> CrushResult<Either<T, StreamControlMessage>> {
        if let Ok(res) = self.result_receiver.try_recv() {
            return Ok(Either::Left(res));
        }
        let outcome = select! {
            recv(self.result_receiver) -> result => match result {
                Ok(res) => Ok(Either::Left(res)),
                Err(err) => Err(err.into()),
            },
            recv(self.control_receiver) -> control => match control {
                Ok(msg) => Ok(Either::Right(msg)),
                Err(err) => Err(err.into()),
            },
        };
        match outcome {
            Ok(Either::Right(_)) => {
                if let Ok(res) = self.result_receiver.try_recv() {
                    return Ok(Either::Left(res));
                }
                outcome
            }
            _ => outcome,
        }
    }

    /// Like `join`, but never blocks: `None` means the thread hasn't finished (or sent a
    /// control message) yet, in which case nothing was consumed and a later `join`/
    /// `try_join` call can still observe it.
    pub fn try_join(&self) -> Option<CrushResult<Either<T, StreamControlMessage>>> {
        if let Ok(res) = self.result_receiver.try_recv() {
            return Some(Ok(Either::Left(res)));
        }
        if let Ok(msg) = self.control_receiver.try_recv() {
            return Some(Ok(Either::Right(msg)));
        }
        None
    }

    /// Like `try_join`, but only ever looks at the thread's real result -- never the
    /// control channel. `try_join`'s own destructive peek at `control_receiver` is
    /// exactly right for a caller specifically interested in *this* thread (a stale
    /// `Terminate`/`Resume` sitting there is as good as a real result to them), but
    /// wrong for `ThreadStore::reap`'s unscoped, repeated sweep across every orphaned
    /// thread: a thread whose own work never actually checks for termination (e.g. a
    /// `while {$true} {}` branch, by design -- see `tests/resume_after_terminate_shows_
    /// current_status.crush`) still has that same stale message sitting in its control
    /// channel, genuinely finished or not. Draining it speculatively here, only to
    /// decide "not done yet" and leave the thread in place, would silently throw the
    /// message away -- the *real* `join`/`try_join` call waiting to resolve this thread
    /// via that exact message (e.g. the process's own final shutdown `join`) would then
    /// find the control channel empty and block forever on a thread that was never
    /// going to produce a real result at all. Confirmed directly: this is exactly what
    /// used to hang `tests/tee_branch_respects_job_control.crush` at process exit.
    pub fn try_recv_result(&self) -> Option<T> {
        self.result_receiver.try_recv().ok()
    }
}

/// The fan-out loop behind `spawn_control_fanout`, factored out so it's directly
/// testable without needing a full `CommandContext`/`ThreadStore` (it's a blocking
/// loop, so it still needs to run on its own thread to test -- just not necessarily
/// one spawned through the full crush job-control machinery). Re-sends every message
/// read from `control` to each of `senders`, in order, until either `control` itself
/// disconnects, or `shutdown` fires -- see `TableOutputStream::control`'s doc comment
/// for why every worker/branch thread needs its own receiver fed from here rather than
/// a plain clone of `control`, and `spawn_control_fanout`'s own doc comment for why
/// `shutdown` (not just `control` disconnecting) is essential: the caller's `control` is
/// the whole job's shared one, which won't disconnect until every thread under that job
/// -- this one included -- has already exited. Without an independent way out, this
/// loop would still be waiting on `control` forever, and the job could never actually
/// finish.
pub fn broadcast_control(
    control: Receiver<StreamControlMessage>,
    senders: Vec<Sender<StreamControlMessage>>,
    shutdown: Receiver<()>,
) {
    loop {
        select! {
            recv(control) -> msg => match msg {
                Ok(m) => {
                    for s in &senders {
                        let _ = s.send(m);
                    }
                }
                Err(_) => return,
            },
            recv(shutdown) -> _ => return,
        }
    }
}

/// Spawns one dedicated fan-out thread, named `name` (e.g. `"$group.control-fanout"`,
/// `"$tee.control-fanout"`), and returns `count` receivers, each independently seeing
/// every message `control` does -- unlike a plain `Receiver::clone()`, which only ever
/// delivers each message to whichever one clone claims it first (see
/// `TableOutputStream::control`'s doc comment). Used to give every one of a command's
/// several worker/branch threads its own working copy of the job's control channel
/// instead of the single shared one `CommandContext::initialize_output` registered --
/// without this, only one of them could ever actually be paused/terminated (this is
/// exactly the bug $stream.group had, and $stream.tee's branches had, before each grew
/// its own call to this).
///
/// Also returns a `Sender<()>` the caller must fire once every one of the `count`
/// workers/branches this fan-out feeds has finished -- see `broadcast_control`'s own doc
/// comment for why that's essential rather than optional cleanup.
pub fn spawn_control_fanout(
    context: &CommandContext,
    name: &str,
    control: Receiver<StreamControlMessage>,
    count: usize,
) -> CrushResult<(Vec<Receiver<StreamControlMessage>>, Sender<()>)> {
    let mut senders = Vec::with_capacity(count);
    let mut receivers = Vec::with_capacity(count);
    for _ in 0..count {
        let (s, r) = unbounded();
        senders.push(s);
        receivers.push(r);
    }
    let (shutdown_sender, shutdown_receiver) = crossbeam::channel::bounded(1);
    context.global_state.threads().spawn(
        name,
        &context.next_command_handle(),
        move || {
            broadcast_control(control, senders, shutdown_receiver);
            Ok(())
        },
    )?;
    Ok((receivers, shutdown_sender))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    // Regression test for the actual fix: every one of `count` receivers must see
    // every control message sent through `control`, not just whichever one happens to
    // claim it first (see TableOutputStream::control's doc comment, and
    // pipe::tests::plain_clone_of_an_interruptible_table_output_stream_does_not_broadcast_control
    // for why a plain Receiver clone -- what $stream.group's create_worker_thread used to
    // hand every worker, before this existed -- can't do this). Ends the fan-out loop
    // by dropping control_sender after sending both messages, rather than racing a
    // timeout to detect "no more messages are coming".
    #[test]
    fn broadcast_control_delivers_every_message_to_every_receiver() {
        let (control_sender, control_receiver) = unbounded();
        let (_shutdown_sender, shutdown_receiver) = crossbeam::channel::bounded(1);
        let mut senders = Vec::new();
        let mut receivers = Vec::new();
        for _ in 0..5 {
            let (s, r) = unbounded();
            senders.push(s);
            receivers.push(r);
        }

        let handle =
            std::thread::spawn(move || broadcast_control(control_receiver, senders, shutdown_receiver));

        control_sender.send(StreamControlMessage::Pause).unwrap();
        control_sender.send(StreamControlMessage::Terminate).unwrap();
        drop(control_sender);

        handle.join().expect("broadcast_control thread panicked");

        for (i, r) in receivers.iter().enumerate() {
            let first = r
                .recv_timeout(Duration::from_secs(1))
                .unwrap_or_else(|_| panic!("receiver {i} never saw the Pause message"));
            assert!(
                matches!(first, StreamControlMessage::Pause),
                "receiver {i}'s first message should have been Pause"
            );
            let second = r
                .recv_timeout(Duration::from_secs(1))
                .unwrap_or_else(|_| panic!("receiver {i} never saw the Terminate message"));
            assert!(
                matches!(second, StreamControlMessage::Terminate),
                "receiver {i}'s second message should have been Terminate"
            );
        }
    }

    // Regression test for the deadlock this actually caused in practice (tests/group.crush
    // hung indefinitely once $stream.group started using a real fan-out thread): `control`
    // is the job's own job-wide control channel, registered once for the whole job and
    // never disconnecting until every thread under that job -- the fan-out thread
    // included -- has already exited. Without `shutdown` as an independent way out,
    // broadcast_control would block on `control.recv()` forever in the overwhelmingly
    // common case where nothing ever pauses or terminates the job, and the job could
    // never finish. Bounded wait, not a direct join(): a real hang here must fail this
    // test with a clear message, not hang the whole test binary.
    #[test]
    fn broadcast_control_exits_once_shutdown_fires_even_if_control_never_disconnects() {
        let (_control_sender, control_receiver) = unbounded();
        // _control_sender is kept alive (never dropped) and never sent on, so
        // control_receiver can only ever be unblocked via shutdown.
        let (shutdown_sender, shutdown_receiver) = crossbeam::channel::bounded(1);

        let (done_tx, done_rx) = crossbeam::channel::bounded(1);
        std::thread::spawn(move || {
            broadcast_control(control_receiver, Vec::new(), shutdown_receiver);
            let _ = done_tx.send(());
        });

        shutdown_sender.send(()).unwrap();

        assert!(
            done_rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "broadcast_control did not exit within 5s of its shutdown channel firing, \
             even though control will never disconnect on its own -- this is the exact \
             deadlock a $stream.group job could never finish from"
        );
    }
}
