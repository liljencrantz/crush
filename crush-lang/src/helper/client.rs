//! Crush's side of the helper protocol: a client that owns one running helper process,
//! sends it requests tagged with ids, and lets each caller wait for its own reply (with
//! a timeout) while a reader thread hands replies out as they arrive, in any order. See
//! "The helper client in crush" in
//! `docs/superpowers/specs/2026-12-15-native-command-helpers-design.md`.

use crate::lang::command::native_exec::{VerifiedExec, spawn_verified, verify_exec_file};
use crate::lang::errors::{CrushResult, error};
use crate::lang::helper::check_helper_file;
use crate::lang::helper::protocol::{HelperArgument, HelperRequest, HelperRequestKind, read_reply};
use crate::lang::serialization::{negotiate_as_initiator, serialize_writer_sync};
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;
use crossbeam::channel::{Receiver, RecvTimeoutError, Sender, TryRecvError, bounded};
use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long validation waits for an `output` reply.
pub const OUTPUT_TIMEOUT: Duration = Duration::from_secs(2);
/// How long starting a helper waits for its handshake. Longer than a request's
/// timeout: a process's startup varies a lot more than a running helper's answer does
/// (a busy machine, a first exec of a new binary).
pub const START_TIMEOUT: Duration = Duration::from_secs(10);
/// How long completion waits for a `complete` reply.
pub const COMPLETE_TIMEOUT: Duration = Duration::from_millis(500);
/// This many timed-out waits in a row, with no reply of any kind in between, kill the
/// helper.
pub const MAX_CONSECUTIVE_TIMEOUTS: usize = 3;
/// How long `shutdown` lets a helper exit on its own after closing its stdin.
const SHUTDOWN_GRACE: Duration = Duration::from_millis(500);

/// Refuses a helper whose opened file -- the descriptor that will actually be exec'd,
/// not its path -- is setuid or setgid. `check_helper_file` refuses that too, but by
/// path, and the file may have been swapped since; `spawn_verified` would exec a
/// setuid-eligible target with its privilege, and Linux `fexecve` honours setgid.
fn refuse_privileged(verified: &VerifiedExec) -> CrushResult<()> {
    if verified.has_setuid_or_setgid_bit()? {
        return error("refusing to run a helper with the setuid or setgid bit set");
    }
    Ok(())
}

/// What became of one request.
pub enum HelperOutcome {
    /// The helper answered: a value, or its own error reply.
    Reply(CrushResult<Value>),
    /// No answer within the timeout. The request is abandoned; a late reply is dropped.
    TimedOut,
    /// The helper died (or was killed) before answering, or was already dead.
    Failed,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

struct Slot {
    sender: Sender<HelperOutcome>,
    hook: Option<Box<dyn FnOnce() + Send>>,
}

struct State {
    dead: bool,
    consecutive_timeouts: usize,
    slots: HashMap<u64, Slot>,
}

/// Everything the reader thread and pending replies need. It never refers back to the
/// `HelperClient`, so the reader thread does not keep the client alive.
struct Shared {
    state: Mutex<State>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    child: Mutex<Option<Child>>,
}

impl Shared {
    /// Marks the helper dead and fails every pending request. Outcomes are sent while
    /// holding the state lock, so a request whose slot is gone always has its outcome
    /// in its channel already (see `PendingReply::wait`).
    fn fail_all(&self) {
        let mut state = lock(&self.state);
        state.dead = true;
        for (_, slot) in state.slots.drain() {
            let _ = slot.sender.send(HelperOutcome::Failed);
        }
    }

    /// Kills the helper: fails everything pending, kills and reaps the process (if
    /// there is one) and closes its stdin. Idempotent. The process goes first: a sender
    /// blocked writing to a helper that stopped reading holds the writer lock, and
    /// only the kill unblocks it.
    fn kill(&self) {
        self.fail_all();
        if let Some(mut child) = lock(&self.child).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        drop(lock(&self.writer).take());
    }

    /// Delivers one reply to its request, if anyone is still waiting for it, and resets
    /// the timeout count. Returns the request's hook, to be called without any lock held.
    fn deliver(&self, id: u64, reply: CrushResult<Value>) -> Option<Box<dyn FnOnce() + Send>> {
        let mut state = lock(&self.state);
        state.consecutive_timeouts = 0;
        let slot = state.slots.remove(&id)?;
        let _ = slot.sender.send(HelperOutcome::Reply(reply));
        slot.hook
    }

    fn read_loop(&self, mut read: BufReader<Box<dyn Read + Send>>) {
        let env = Scope::create_root();
        loop {
            match read_reply(&mut read, &env) {
                Ok((id, reply)) => {
                    if let Some(hook) = self.deliver(id, reply) {
                        hook();
                    }
                }
                // End of input, a read error or a malformed reply: the stream can't be
                // trusted any more.
                Err(_) => {
                    self.kill();
                    return;
                }
            }
        }
    }
}

enum Progress {
    Waiting,
    Taken,
    Abandoned,
}

/// The handle for one sent request.
///
/// Its outcome is handed out once: after `wait` or `try_get` has returned a `Reply`
/// or `Failed`, later calls return `Failed`; after a `TimedOut`, later calls return
/// `TimedOut` (the request was abandoned).
pub struct PendingReply {
    id: u64,
    shared: Option<Arc<Shared>>,
    receiver: Receiver<HelperOutcome>,
    progress: Mutex<Progress>,
}

impl PendingReply {
    fn failed() -> PendingReply {
        let (sender, receiver) = bounded(1);
        let _ = sender.send(HelperOutcome::Failed);
        PendingReply {
            id: 0,
            shared: None,
            receiver,
            progress: Mutex::new(Progress::Waiting),
        }
    }

    fn finished(&self) -> Option<HelperOutcome> {
        match *lock(&self.progress) {
            Progress::Waiting => None,
            Progress::Taken => Some(HelperOutcome::Failed),
            Progress::Abandoned => Some(HelperOutcome::TimedOut),
        }
    }

    fn take(&self, outcome: HelperOutcome) -> HelperOutcome {
        *lock(&self.progress) = Progress::Taken;
        outcome
    }

    /// Waits up to `timeout` for the reply. A reply that has already arrived is
    /// returned even for a zero timeout. A timeout abandons the request and counts
    /// towards `MAX_CONSECUTIVE_TIMEOUTS`; reaching it kills the helper.
    pub fn wait(&self, timeout: Duration) -> HelperOutcome {
        if let Some(outcome) = self.finished() {
            return outcome;
        }
        match self.receiver.recv_timeout(timeout) {
            Ok(outcome) => self.take(outcome),
            Err(RecvTimeoutError::Disconnected) => self.take(HelperOutcome::Failed),
            Err(RecvTimeoutError::Timeout) => self.abandon(),
        }
    }

    /// Gives up on the request now, without blocking: a reply that has already arrived
    /// is returned, otherwise the request is abandoned exactly as if `wait` had timed
    /// out, and counts towards `MAX_CONSECUTIVE_TIMEOUTS`. For callers that poll with
    /// `try_get` and keep their own deadline (highlighting), so a helper that never
    /// answers them is still killed.
    pub fn give_up(&self) -> HelperOutcome {
        if let Some(outcome) = self.finished() {
            return outcome;
        }
        match self.receiver.try_recv() {
            Ok(outcome) => self.take(outcome),
            Err(TryRecvError::Disconnected) => self.take(HelperOutcome::Failed),
            Err(TryRecvError::Empty) => self.abandon(),
        }
    }

    /// The timeout path shared by `wait` and `give_up`.
    fn abandon(&self) -> HelperOutcome {
        let Some(shared) = &self.shared else {
            return self.take(HelperOutcome::Failed);
        };
        let mut state = lock(&shared.state);
        if state.slots.remove(&self.id).is_none() {
            // Answered (or failed) between the timeout and taking the lock; the
            // outcome was sent under that lock, so it is in the channel.
            drop(state);
            let outcome = self.receiver.try_recv().unwrap_or(HelperOutcome::Failed);
            return self.take(outcome);
        }
        state.consecutive_timeouts += 1;
        let kill = state.consecutive_timeouts >= MAX_CONSECUTIVE_TIMEOUTS;
        drop(state);
        *lock(&self.progress) = Progress::Abandoned;
        if kill {
            shared.kill();
        }
        HelperOutcome::TimedOut
    }

    /// Returns the outcome if it has already arrived, without blocking. Never counts
    /// as a timeout.
    pub fn try_get(&self) -> Option<HelperOutcome> {
        if let Some(outcome) = self.finished() {
            return Some(outcome);
        }
        match self.receiver.try_recv() {
            Ok(outcome) => Some(self.take(outcome)),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => Some(self.take(HelperOutcome::Failed)),
        }
    }
}

impl Drop for PendingReply {
    /// Forgets the request if no reply has arrived yet, so a caller that stops caring
    /// (e.g. a superseded highlighting request) doesn't leave its slot and hook behind.
    fn drop(&mut self) {
        if let Some(shared) = &self.shared {
            lock(&shared.state).slots.remove(&self.id);
        }
    }
}

/// One running helper. Shared behind an `Arc`; any number of threads may send
/// requests and wait for their replies concurrently. Dropping it shuts the helper down.
pub struct HelperClient {
    shared: Arc<Shared>,
    next_id: AtomicU64,
}

impl HelperClient {
    /// Starts the helper at `path` and performs the pup handshake.
    ///
    /// The helper file is checked again right here, immediately before spawning, since
    /// the check made at discovery time alone would leave a window for it to be
    /// swapped. That check is made with `exec_is_setuid = false`, as the command's
    /// `.exec` isn't known here: the extra root-ownership rule for helpers of setuid
    /// commands is enforced at discovery. The helper's stderr is passed through.
    pub fn start(path: &Path) -> CrushResult<Arc<HelperClient>> {
        let path = check_helper_file(path, false)?;
        let verified = verify_exec_file(&path)?;
        refuse_privileged(&verified)?;
        // In its own process group: the terminal's Ctrl-C/Ctrl-Z are for the
        // foreground job, and must not kill or stop the session's helpers.
        let mut child = spawn_verified(verified, Stdio::inherit(), true)?;
        let streams = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => Ok((stdin, stdout)),
            _ => error("Expected piped stdin and stdout for the helper"),
        };
        let (stdin, stdout) = match streams {
            Ok(s) => s,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        HelperClient::from_streams(
            Box::new(BufWriter::new(stdin)),
            Box::new(stdout),
            Some(child),
        )
    }

    /// Runs a client over already-open streams: performs the handshake (giving up
    /// after `START_TIMEOUT`) and starts the reader thread. `child`, if given, is
    /// killed if the handshake fails and is owned by the client from then on.
    pub fn from_streams(
        write: Box<dyn Write + Send>,
        read: Box<dyn Read + Send>,
        child: Option<Child>,
    ) -> CrushResult<Arc<HelperClient>> {
        let kill_child = |child: Option<Child>| {
            if let Some(mut child) = child {
                let _ = child.kill();
                let _ = child.wait();
            }
        };
        // The handshake runs on its own thread so a helper that never answers can't
        // hang the caller. If it times out, killing the child ends that thread.
        let (sender, receiver) = bounded(1);
        let spawned = std::thread::Builder::new()
            .name("helper-client:handshake".to_string())
            .spawn(move || {
                let mut write = write;
                let mut read = BufReader::new(read);
                let result = negotiate_as_initiator(&mut write, &mut read, None);
                let _ = sender.send(result.map(|_| (write, read)));
            });
        if let Err(e) = spawned {
            kill_child(child);
            return Err(e.into());
        }
        let (write, read) = match receiver.recv_timeout(START_TIMEOUT) {
            Ok(Ok(streams)) => streams,
            Ok(Err(e)) => {
                kill_child(child);
                return Err(e);
            }
            Err(_) => {
                kill_child(child);
                return error("The helper did not complete the pup handshake in time");
            }
        };
        let shared = Arc::new(Shared {
            state: Mutex::new(State {
                dead: false,
                consecutive_timeouts: 0,
                slots: HashMap::new(),
            }),
            writer: Mutex::new(Some(write)),
            child: Mutex::new(child),
        });
        let reader_shared = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("helper-client:read".to_string())
            .spawn(move || reader_shared.read_loop(read));
        if let Err(e) = spawned {
            shared.kill();
            return Err(e.into());
        }
        Ok(Arc::new(HelperClient {
            shared,
            next_id: AtomicU64::new(1),
        }))
    }

    /// Sends a request without waiting for its reply.
    pub fn send(
        &self,
        command: &str,
        arguments: Vec<HelperArgument>,
        kind: HelperRequestKind,
    ) -> PendingReply {
        self.send_inner(command, arguments, kind, None)
    }

    /// Like `send`, but calls `on_reply` (on the reader thread, after the reply has been
    /// made available to `try_get`) when the reply arrives. It is not called if the
    /// request times out or the helper dies, or if the `PendingReply` is dropped first.
    /// Timeouts only count towards `MAX_CONSECUTIVE_TIMEOUTS` through
    /// `PendingReply::wait`; a request only ever polled with `try_get` never times out.
    pub fn send_with_hook(
        &self,
        command: &str,
        arguments: Vec<HelperArgument>,
        kind: HelperRequestKind,
        on_reply: Box<dyn FnOnce() + Send>,
    ) -> PendingReply {
        self.send_inner(command, arguments, kind, Some(on_reply))
    }

    fn send_inner(
        &self,
        command: &str,
        arguments: Vec<HelperArgument>,
        kind: HelperRequestKind,
        hook: Option<Box<dyn FnOnce() + Send>>,
    ) -> PendingReply {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let request = HelperRequest {
            id,
            command: command.to_string(),
            arguments,
            kind,
        };
        let (sender, receiver) = bounded(1);
        {
            let mut state = lock(&self.shared.state);
            if state.dead {
                return PendingReply::failed();
            }
            state.slots.insert(id, Slot { sender, hook });
        }
        let written = match lock(&self.shared.writer).as_mut() {
            Some(w) => serialize_writer_sync(request.to_value(), w.as_mut())
                .and_then(|()| w.flush().map_err(Into::into)),
            None => error("The helper's input is closed"),
        };
        if written.is_err() {
            self.shared.kill();
        }
        PendingReply {
            id,
            shared: Some(self.shared.clone()),
            receiver,
            progress: Mutex::new(Progress::Waiting),
        }
    }

    pub fn is_dead(&self) -> bool {
        lock(&self.shared.state).dead
    }

    /// Fails every pending request, closes the helper's stdin, gives it
    /// `SHUTDOWN_GRACE` to exit on its own, then kills it. Idempotent.
    pub fn shutdown(&self) {
        self.shared.fail_all();
        // A sender blocked writing to a helper that stopped reading holds the writer
        // lock; don't wait for it here; the kill below unblocks it.
        if let Ok(mut writer) = self.shared.writer.try_lock() {
            writer.take();
        }
        let child = lock(&self.shared.child).take();
        if let Some(mut child) = child {
            let deadline = Instant::now() + SHUTDOWN_GRACE;
            let exited = loop {
                match child.try_wait() {
                    Ok(Some(_)) => break true,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(10))
                    }
                    _ => break false,
                }
            };
            if !exited {
                let _ = child.kill();
                let _ = child.wait();
            }
        }
        drop(lock(&self.shared.writer).take());
    }
}

impl Drop for HelperClient {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::helper::protocol::PipeInput;
    use crate::lang::helper::serve::{Responder, serve_on};
    use crate::lang::serialization::{
        PUP_SUPPORTED_LIVE_VERSIONS, deserialize_reader_sync, negotiate_as_responder,
    };
    use crate::lang::state::scope::Scope;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixStream;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    const LONG: Duration = Duration::from_secs(5);

    fn kind() -> HelperRequestKind {
        HelperRequestKind::Output {
            input: PipeInput::None,
            receiver: None,
        }
    }

    /// Two one-way socket pairs, so closing the client's write side is a real end of
    /// input for the fake helper (a cloned single socket would keep it open).
    fn pipes() -> ((UnixStream, UnixStream), (UnixStream, UnixStream)) {
        let (client_write, helper_read) = UnixStream::pair().unwrap();
        let (helper_write, client_read) = UnixStream::pair().unwrap();
        ((client_write, client_read), (helper_read, helper_write))
    }

    fn fake(
        handler: impl Fn(HelperRequest, Responder) + Send + Sync + 'static,
    ) -> Arc<HelperClient> {
        let ((cw, cr), (hr, hw)) = pipes();
        std::thread::spawn(move || {
            let _ = serve_on(hr, hw, handler);
        });
        HelperClient::from_streams(Box::new(cw), Box::new(cr), None).unwrap()
    }

    fn reply_text(outcome: HelperOutcome) -> String {
        match outcome {
            HelperOutcome::Reply(Ok(v)) => v.to_string(),
            HelperOutcome::Reply(Err(e)) => panic!("error reply: {}", e.message()),
            HelperOutcome::TimedOut => panic!("timed out"),
            HelperOutcome::Failed => panic!("failed"),
        }
    }

    #[test]
    fn replies_reach_their_own_requests_out_of_order() {
        let held: Mutex<Option<Responder>> = Mutex::new(None);
        let client = fake(move |req, resp| {
            if req.command == "first" {
                *held.lock().unwrap() = Some(resp);
            } else {
                resp.reply(Ok(Value::from("second")));
                held.lock()
                    .unwrap()
                    .take()
                    .unwrap()
                    .reply(Ok(Value::from("first")));
            }
        });
        let first = client.send("first", vec![], kind());
        let second = client.send("second", vec![], kind());
        assert_eq!(reply_text(second.wait(LONG)), "second");
        assert_eq!(reply_text(first.wait(LONG)), "first");
    }

    #[test]
    fn a_slow_reply_times_out_and_is_dropped_later() {
        let client = fake(|req, resp| {
            if req.command == "slow" {
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(300));
                    resp.reply(Ok(Value::from("slow")));
                });
            } else {
                resp.reply(Ok(Value::from(req.command.as_str())));
            }
        });
        let slow = client.send("slow", vec![], kind());
        assert!(matches!(
            slow.wait(Duration::from_millis(50)),
            HelperOutcome::TimedOut
        ));
        let fast = client.send("fast", vec![], kind());
        assert_eq!(reply_text(fast.wait(LONG)), "fast");
        std::thread::sleep(Duration::from_millis(500));
        // The late reply was dropped; the abandoned request stays timed out.
        assert!(matches!(slow.wait(Duration::ZERO), HelperOutcome::TimedOut));
        assert!(!client.is_dead());
        let after = client.send("after", vec![], kind());
        assert_eq!(reply_text(after.wait(LONG)), "after");
    }

    #[test]
    fn three_timeouts_in_a_row_kill_the_helper() {
        let client = fake(|_, _resp| {});
        let bystander = client.send("bystander", vec![], kind());
        for _ in 0..MAX_CONSECUTIVE_TIMEOUTS {
            assert!(!client.is_dead());
            let p = client.send("hang", vec![], kind());
            assert!(matches!(
                p.wait(Duration::from_millis(20)),
                HelperOutcome::TimedOut
            ));
        }
        assert!(client.is_dead());
        assert!(matches!(bystander.wait(LONG), HelperOutcome::Failed));
        assert!(matches!(
            client.send("late", vec![], kind()).wait(Duration::ZERO),
            HelperOutcome::Failed
        ));
    }

    #[test]
    fn give_up_counts_as_a_timeout() {
        let client = fake(|req, resp| {
            if req.command != "hang" {
                resp.reply(Ok(Value::from("here")));
            }
        });
        // A reply that has already arrived is handed out, not given up on.
        let p = client.send("ok", vec![], kind());
        let start = std::time::Instant::now();
        while lock(&client.shared.state).slots.contains_key(&p.id) {
            assert!(start.elapsed() < LONG);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(reply_text(p.give_up()), "here");
        for _ in 0..MAX_CONSECUTIVE_TIMEOUTS {
            assert!(!client.is_dead());
            let p = client.send("hang", vec![], kind());
            assert!(matches!(p.give_up(), HelperOutcome::TimedOut));
            assert!(matches!(p.give_up(), HelperOutcome::TimedOut));
        }
        assert!(client.is_dead());
    }

    #[test]
    fn a_reply_resets_the_timeout_count() {
        let client = fake(|req, resp| {
            if req.command != "hang" {
                resp.reply(Ok(Value::Empty));
            }
        });
        for _ in 0..(MAX_CONSECUTIVE_TIMEOUTS * 2) {
            let p = client.send("hang", vec![], kind());
            assert!(matches!(
                p.wait(Duration::from_millis(10)),
                HelperOutcome::TimedOut
            ));
            if client.is_dead() {
                panic!("killed despite replies in between");
            }
            let ok = client.send("ok", vec![], kind());
            assert!(matches!(ok.wait(LONG), HelperOutcome::Reply(Ok(_))));
        }
    }

    #[test]
    fn a_zero_timeout_still_returns_an_arrived_reply() {
        let client = fake(|_, resp| resp.reply(Ok(Value::from("here"))));
        let p = client.send("c", vec![], kind());
        let start = std::time::Instant::now();
        while p.try_get().is_none() {
            assert!(start.elapsed() < LONG);
            std::thread::sleep(Duration::from_millis(5));
        }
        let p = client.send("c", vec![], kind());
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(reply_text(p.wait(Duration::ZERO)), "here");
    }

    #[test]
    fn garbage_kills_the_helper() {
        let ((cw, cr), (mut hr, mut hw)) = pipes();
        std::thread::spawn(move || {
            negotiate_as_responder(&mut hr, &mut hw, PUP_SUPPORTED_LIVE_VERSIONS).unwrap();
            // Wait for the request, then answer with bytes that are no valid frame
            // (an over-long length varint), and keep the stream open.
            let _ = deserialize_reader_sync(&mut hr, &Scope::create_root());
            hw.write_all(&[0xff; 16]).unwrap();
            hw.flush().unwrap();
            let _ = std::io::copy(&mut hr, &mut std::io::sink());
        });
        let client = HelperClient::from_streams(Box::new(cw), Box::new(cr), None).unwrap();
        let p = client.send("c", vec![], kind());
        assert!(matches!(p.wait(LONG), HelperOutcome::Failed));
        assert!(client.is_dead());
    }

    #[test]
    fn eof_fails_pending_requests() {
        let ((cw, cr), (mut hr, mut hw)) = pipes();
        std::thread::spawn(move || {
            negotiate_as_responder(&mut hr, &mut hw, PUP_SUPPORTED_LIVE_VERSIONS).unwrap();
            let _ = deserialize_reader_sync(&mut hr, &Scope::create_root());
            drop(hw);
            let _ = std::io::copy(&mut hr, &mut std::io::sink());
        });
        let client = HelperClient::from_streams(Box::new(cw), Box::new(cr), None).unwrap();
        let p = client.send("c", vec![], kind());
        assert!(matches!(p.wait(LONG), HelperOutcome::Failed));
        assert!(client.is_dead());
    }

    #[test]
    fn send_with_hook_calls_the_hook_on_reply() {
        let client = fake(|_, resp| resp.reply(Ok(Value::from("hooked"))));
        let (tx, rx) = crossbeam::channel::bounded(1);
        let called = Arc::new(AtomicBool::new(false));
        let c = called.clone();
        let p = client.send_with_hook(
            "c",
            vec![],
            kind(),
            Box::new(move || {
                c.store(true, Ordering::SeqCst);
                let _ = tx.send(());
            }),
        );
        rx.recv_timeout(LONG).unwrap();
        assert!(called.load(Ordering::SeqCst));
        // The reply is already there by the time the hook runs.
        assert_eq!(reply_text(p.try_get().unwrap()), "hooked");
    }

    #[test]
    fn shutdown_is_idempotent_and_fails_pending() {
        let client = fake(|_, _resp| {});
        let p = client.send("c", vec![], kind());
        client.shutdown();
        client.shutdown();
        assert!(client.is_dead());
        assert!(matches!(p.wait(LONG), HelperOutcome::Failed));
    }

    #[test]
    fn a_dropped_pending_reply_forgets_its_slot() {
        let client = fake(|_, _resp| {});
        let p = client.send_with_hook("c", vec![], kind(), Box::new(|| {}));
        assert_eq!(lock(&client.shared.state).slots.len(), 1);
        drop(p);
        assert!(lock(&client.shared.state).slots.is_empty());
        assert!(!client.is_dead());
    }

    #[test]
    fn the_opened_file_is_refused_if_setuid_or_setgid() {
        use std::os::unix::fs::PermissionsExt;
        let dir =
            std::env::temp_dir().join(format!("crush_helper_client_suid_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("helper");
        std::fs::write(&path, "#!/bin/sh\n").unwrap();
        for (mode, refused) in [(0o755, false), (0o4755, true), (0o2755, true)] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, mode);
            let verified = verify_exec_file(&path).unwrap();
            match refuse_privileged(&verified) {
                Ok(()) => assert!(!refused, "mode {:o} accepted", mode),
                Err(e) => {
                    assert!(refused, "mode {:o} refused", mode);
                    assert!(e.message().contains("setuid or setgid"), "{}", e.message());
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn start_runs_a_real_helper_process() {
        // A helper that is just a shell script: it can't speak pup, so the handshake
        // fails, which must be an `Err` from `start`, not a hang.
        let dir = std::env::temp_dir().join(format!("crush_helper_client_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("helper");
        std::fs::write(&path, "#!/bin/sh\necho nonsense\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        match HelperClient::start(&path) {
            Ok(_) => panic!("a helper that can't speak pup started"),
            Err(e) => assert!(e.message().contains("pup"), "{}", e.message()),
        }
        // An unsafe helper file is refused before anything is spawned.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o777)).unwrap();
        match HelperClient::start(&path) {
            Ok(_) => panic!("a world-writable helper started"),
            Err(e) => assert!(e.message().contains("writable"), "{}", e.message()),
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
