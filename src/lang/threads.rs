use crate::lang::errors::CrushResult;
use crate::lang::job_control::{
    ChannelBasedController, InterruptibleJoinHandle, StreamControlMessage, TaskId,
};
use crate::lang::printer::Printer;
use crate::lang::state::handles::CommandHandle;
use crate::lang::state::id::{CommandId, JobId};
use chrono::{DateTime, Local, Utc};
use crossbeam::channel::unbounded;
use crossbeam::channel::bounded;
use itertools::Either;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use parking_lot::Mutex;
use std::thread;

/// A thread pool -- a worker here is a real OS thread that, instead of exiting
/// once its task is done, goes back to waiting on a shared task queue, so most
/// `ThreadStore::spawn` calls reuse an already-running thread instead of paying
/// for a fresh OS thread every time. This replaces an earlier, different approach
/// (skipping the spawn entirely once already off the main thread), which turned
/// out to have real job-control correctness problems of its own -- see the commit
/// introducing this.
///
/// Thread reuse means thread-local state can now carry over between unrelated
/// tasks that happen to land on the same worker, where it previously couldn't
/// (every task used to get a brand new thread, torn down at task end). Checked
/// against every `thread_local!` in this codebase: `dict.rs`'s `MATERIALIZING` set
/// is scoped with an insert/remove pair around each call (removed even on error),
/// so it is unaffected; `dbus.rs`'s per-thread `CONNECTIONS` cache is a deliberate
/// cross-call cache already, and reuse across unrelated commands landing on the
/// same worker is a benign extension of that, not a new bug -- its only
/// consequence is that a connection now stays open for the pool worker's whole
/// lifetime (until process exit) rather than closing at the end of whichever task
/// opened it, same general trade-off as the pool's own worker threads not exiting.
///
/// Deliberately elastic, not a fixed-size pool: crush's own nested dispatch is
/// recursive (a closure's body can itself block waiting on another closure call,
/// which can block waiting on another, arbitrarily deep -- e.g. generate_docs.crush's
/// own namespace crawl). A *fixed*-size pool deadlocks the moment that nesting depth
/// exceeds the worker count -- confirmed directly, hung immediately with a
/// hard-coded worker count sized to `available_parallelism()`, every worker
/// permanently parked waiting on a nested task with none left to ever run it.
/// `IDLE_WORKERS` tracks how many workers are currently parked waiting for work;
/// `spawn` below only trusts the pool to pick a task up when that count is > 0,
/// and spawns a genuinely fresh thread (which then joins the pool as a new
/// permanent worker once it's done) otherwise -- so the pool only ever grows to
/// whatever peak concurrent depth is actually reached, never deadlocks, and still
/// reuses threads for everything shallower than that peak.
struct ThreadPool {
    task_sender: crossbeam::channel::Sender<Box<dyn FnOnce() + Send>>,
    task_receiver: crossbeam::channel::Receiver<Box<dyn FnOnce() + Send>>,
}

impl ThreadPool {
    /// Atomically claims one "idle worker" slot for the task about to be enqueued,
    /// spawning a fresh worker to make up for it if there wasn't actually one
    /// available -- called from `ThreadStore::spawn` right before handing off a
    /// task, so the pool grows to whatever nesting depth is actually reached
    /// instead of deadlocking once every existing worker is itself parked waiting
    /// on a nested task.
    ///
    /// Confirmed as a real, not just theoretical, bug: an earlier version did a
    /// plain `load` here (not a claim) and left `worker_loop` doing its own
    /// decrement on top -- two problems at once. The `load`-then-send was racy (two
    /// concurrent callers could both see the same one idle worker and both skip
    /// spawning, even though only one of them can actually claim it, stranding the
    /// other task in the queue forever with no worker left to notice); reproduced
    /// directly with `tests/group.crush`, which hung every time, standalone, not
    /// just under parallel test load. `fetch_sub` here is a single atomic
    /// read-and-decrement -- the hardware serializes concurrent callers against
    /// each other, so at most one of them can see any given slot. The double
    /// decrement was a separate bug on top: `worker_loop` no longer decrements at
    /// all, since this call already claims the slot at enqueue time, before the
    /// worker even picks the task up.
    fn grow_if_no_idle_worker(&self) {
        if IDLE_WORKERS.fetch_sub(1, Ordering::SeqCst) <= 0 {
            spawn_worker(self.task_receiver.clone());
        }
    }
}

static POOL: OnceLock<ThreadPool> = OnceLock::new();
static IDLE_WORKERS: AtomicI64 = AtomicI64::new(0);
static NEXT_WORKER_ID: AtomicUsize = AtomicUsize::new(0);

fn worker_loop(task_receiver: crossbeam::channel::Receiver<Box<dyn FnOnce() + Send>>) {
    loop {
        // No corresponding decrement after `recv()` returns -- the sender already
        // claimed this slot via `grow_if_no_idle_worker`'s own fetch_sub, at the
        // moment the task was enqueued, not whenever some worker happens to pick
        // it up.
        IDLE_WORKERS.fetch_add(1, Ordering::SeqCst);
        let Ok(task) = task_receiver.recv() else {
            return;
        };
        task();
    }
}

fn spawn_worker(task_receiver: crossbeam::channel::Receiver<Box<dyn FnOnce() + Send>>) {
    let id = NEXT_WORKER_ID.fetch_add(1, Ordering::SeqCst);
    thread::Builder::new()
        .name(format!("pool-worker-{}", id))
        .spawn(move || worker_loop(task_receiver))
        .expect("failed to spawn thread pool worker");
}

fn pool() -> &'static ThreadPool {
    POOL.get_or_init(|| {
        let (task_sender, task_receiver) =
            crossbeam::channel::unbounded::<Box<dyn FnOnce() + Send>>();
        // Just one worker upfront, not available_parallelism() of them: OS thread
        // creation is fast enough that there's no need to pay for a batch of workers
        // that might never all be needed (e.g. a script that only ever dispatches one
        // thing at a time). `grow_if_no_idle_worker` already spawns more on demand, the
        // same path that lets the pool grow past any fixed count in the first place.
        spawn_worker(task_receiver.clone());
        ThreadPool {
            task_sender,
            task_receiver,
        }
    })
}

/// A per-spawned-thread receipt, handed back by `ThreadStore::spawn`.
///
/// While this is alive, `ThreadStore::reap`'s global sweep leaves the thread alone even
/// once it's finished -- it's the caller's job to join it (directly, by id/job-id, or
/// indirectly by tucking this handle into a stream value's producer tag for a later
/// drain to join). Dropping it marks the thread's `ThreadData` entry `zombie`, which is
/// what actually orphans it: only then is `reap` free to join it on its next pass and
/// report any error directly, the same way it always has for a background job nobody
/// ever came back to check on.
///
/// Deliberately not `Clone`: nothing in this codebase ever needs two outstanding claims
/// on the same thread at once -- `spawn` hands out exactly one of these, and every
/// consumer (a direct join, the `Vec` collected across a job's stages, a stream's
/// producer tag) moves it rather than copies it, all the way through to the single
/// point where it's finally joined or simply allowed to drop. That single owner is what
/// lets a plain `bool`, flipped on that one `Drop`, stand in for what would otherwise
/// need an `Arc`/`Weak` refcount.
///
/// This is what actually closes the race `try_join_job`'s own doc comment describes
/// `reap` as having caused before it was scoped to a specific job id: that scoping
/// stopped `try_join_job`/`join_job` calls from stealing each *other's* threads, but
/// did nothing about the plain, unscoped `reap` sweep (still called from every new
/// job's own creation) racing a *deferred* claim -- a stream value that hasn't been
/// drained yet -- which is exactly the gap this closes instead.
pub struct ThreadHandle {
    id: TaskId,
    store: ThreadStore,
}

impl ThreadHandle {
    pub fn id(&self) -> TaskId {
        self.id
    }
}

impl Drop for ThreadHandle {
    fn drop(&mut self) {
        self.store.mark_orphaned(self.id);
    }
}

/**
A thread management utility. Spawn, track and join on threads.
*/
#[allow(dead_code)] // Command is never read but is needed for resource tracking
struct ThreadData {
    handle: InterruptibleJoinHandle<CrushResult<()>>,
    // Utc, not Local -- Local::now() resolves the system's timezone/DST rules, which
    // (at least via chrono on this platform) is a one-time ~2,100-allocation cost paid
    // the first time *anything* in the process calls it. Spawning a thread is hot and
    // frequent (every background job, every `$(...)`), so paying that cost here would
    // make it unpredictable which innocuous command first triggers it. Utc::now() needs
    // none of that, and current_threads() below converts to Local only when a thread
    // listing is actually displayed -- a deliberate, rare action, not a hot path.
    creation_time: DateTime<Utc>,
    command: CommandHandle,
    job_id: JobId,
    command_id: CommandId,
    /// Set once this thread's `ThreadHandle` has been dropped (see that type's own doc
    /// comment). `reap`'s global sweep only ever touches a thread once this is true.
    zombie: bool,
    /// Set by `detach` (see its own doc comment): excludes this thread from
    /// `thread_ids_for_job`'s own lookup (so `join_job`/`try_join_job` -- and so
    /// `Job::eval`'s "join every thread registered under this job" step -- no longer
    /// wait on it) and from the full, shell-exit-time `join` sweep below. Implies
    /// `zombie` is also set, the same as dropping its `ThreadHandle` would, so `reap`
    /// still reports it -- whenever it actually finishes -- the same way an abandoned
    /// background job's thread already is.
    detached: bool,
}

struct ThreadStoreInternal {
    threads: Vec<ThreadData>,
}

pub struct ThreadDescription {
    pub name: String,
    pub creation_time: DateTime<Local>,
    pub job_id: JobId,
    pub command_id: CommandId,
}

#[derive(Clone)]
pub struct ThreadStore {
    data: Arc<Mutex<ThreadStoreInternal>>,
}

impl ThreadStore {
    pub fn new() -> ThreadStore {
        ThreadStore {
            data: Arc::from(Mutex::new(ThreadStoreInternal {
                threads: Vec::new(),
            })),
        }
    }

    /**
    Spawn a new thread
    */
    pub fn spawn<F>(&self, name: &str, command: &CommandHandle, f: F) -> CrushResult<ThreadHandle>
    where
        F: FnOnce() -> CrushResult<()>,
        F: Send + 'static,
    {
        let (control_sender, control_receiver) = unbounded();
        let (result_sender, result_receiver) = bounded(1);

        command.register(Arc::from(ChannelBasedController::new(control_sender)));

        // `TaskId::new()` (see job_control.rs) is a synthetic, crush-owned id, not a
        // real `std::thread::ThreadId` -- the whole point of the pool is that this
        // call returns before any worker has necessarily picked the task up, so
        // there's no real OS thread id to report synchronously yet. An earlier
        // version waited for one via a one-shot channel the task itself reported
        // `thread::current().id()` into, which reintroduced exactly the problem
        // pooling is meant to avoid: this call can be made *from* a worker that's
        // itself on the critical path for something the queued task is waiting
        // behind, and blocking here to learn an id nothing downstream needs
        // synchronously is a real, reproducible deadlock -- confirmed directly,
        // `tests/group.crush` hung on it every time. A second, earlier fix used the
        // *calling* thread's own id as a non-blocking placeholder instead, but that
        // collides whenever one thread makes multiple `spawn` calls (e.g. `group`'s
        // own 16 worker threads, all spawned from `group`'s single dispatching
        // thread) -- confirmed directly too, it broke `mark_orphaned`/`join_one`/
        // `reap`'s id-keyed lookups across a wide swath of job-control tests.
        // `TaskId::new()` is a plain atomic counter: always available immediately,
        // and always unique per call, with no dependency on any real thread at all.
        let name_owned = name.to_string();
        let id = TaskId::new();
        let pool = pool();
        pool.grow_if_no_idle_worker();
        pool
            .task_sender
            .send(Box::new(move || {
                let res = f();
                let _ = result_sender.send(res);
            }))
            .expect("thread pool worker queue unexpectedly disconnected");
        let handle2 = InterruptibleJoinHandle::new(id, Some(&name_owned), result_receiver, control_receiver);
        let mut data = self.data.lock();
        data.threads.push(ThreadData {
            handle: handle2,
            creation_time: Utc::now(),
            command: command.clone(),
            job_id: command.job_handle.id(),
            command_id: command.id,
            zombie: false,
            detached: false,
        });
        Ok(ThreadHandle {
            id,
            store: self.clone(),
        })
    }

    /// Mark `id`'s thread as orphaned -- called exactly once, from `ThreadHandle`'s own
    /// `Drop` impl. A no-op if the thread has already been removed from `self.data`
    /// (joined directly by id elsewhere, or already reaped): a `ThreadHandle` dropping
    /// after its thread was already joined isn't an error, just the common case.
    fn mark_orphaned(&self, id: TaskId) {
        let mut data = self.data.lock();
        if let Some(t) = data.threads.iter_mut().find(|t| t.handle.id() == id) {
            t.zombie = true;
        }
    }

    /// Excludes `id`'s thread from job-level tracking from this point on: it no longer
    /// shows up in `thread_ids_for_job`'s own lookup (so `join_job`/`try_join_job` --
    /// and so `Job::eval`'s "join every thread registered under this job" step -- stop
    /// waiting on it), and the full, shell-exit-time `join` sweep leaves it alone too.
    /// A no-op if `id` is no longer tracked at all (already joined or reaped).
    ///
    /// For a thread whose own result nothing downstream ever actually needs (`cmd`'s
    /// own stderr-reading thread, which only ever calls `warn()` as a side effect --
    /// see cmd.rs), the caller can detach it immediately after spawning and never look
    /// at it again. For one whose result *does* matter in the common case (`timeit`'s
    /// own stdout-draining "output consumer" thread -- see timeit.rs), the caller
    /// should still prefer a normal `join_one`/`try_join_one`, falling back to this
    /// only once it's known that waiting any further isn't worth it -- e.g. the real
    /// external process the thread is reading from has already exited, but the read
    /// itself is still blocked because something *else* (an orphaned descendant that
    /// inherited the same pipe) is still holding it open. Exactly like backgrounding a
    /// stuck foreground job (Ctrl-Z, or a trailing `&`): the thread keeps running,
    /// unsupervised, for as long as it takes to actually finish (`reap`'s own sweep
    /// picks up its eventual result -- see the `detached` field's own doc comment --
    /// the same way it already does for an abandoned background job), and nothing here
    /// ever blocks waiting for that.
    pub fn detach(&self, id: TaskId) {
        let mut data = self.data.lock();
        if let Some(t) = data.threads.iter_mut().find(|t| t.handle.id() == id) {
            t.detached = true;
            t.zombie = true;
        }
    }

    /**
    Block calling thread until all other threads have exited. Detached threads (see
    `detach`) are deliberately left out of this sweep -- the whole point of detaching
    one is that nothing should ever block waiting for it again, including this, the
    last such wait before the process itself exits. Process exit reclaims it (and
    whatever OS-level work it's still blocked on) regardless of what it's doing; that's
    what actually "kills" it, not a graceful join this function could perform instead.
    */
    pub fn join(&self, printer: &Printer) {
        loop {
            let mut data = self.data.lock();
            let idx = match data.threads.iter().position(|t| !t.detached) {
                None => break,
                Some(idx) => idx,
            };
            let h = data.threads.remove(idx);
            drop(data);
            printer.handle_error(h.handle.join());
        }
    }

    /**
    Error report every *orphaned* thread that has already exited -- one whose
    `ThreadHandle` has already been dropped, marking it `zombie` (see that type's own
    doc comment). A thread whose handle is still held is left alone even if it has
    already finished: something
    else -- a direct `join_job`/`try_join_job` call, or a stream value still waiting to
    be drained -- is specifically responsible for it, and stealing its result out from
    under that would silently turn a real failure into a plain, swallowed disconnection
    (confirmed directly: this is exactly what used to happen to `try`/`catch` around a
    stream-producing command whose failure is only discoverable once its output is
    actually read, e.g. `uniq` on an unhashable column -- a concurrently created,
    entirely unrelated job's own routine `reap` call could win the race to join the
    failing thread first, printing its error here instead of letting it reach the
    `catch` clause waiting for it).
    */
    pub fn reap(&self, printer: &Printer) {
        let ids: Vec<TaskId> = {
            let data = self.data.lock();
            data.threads
                .iter()
                .filter(|t| t.zombie)
                .map(|t| t.handle.id())
                .collect()
        };
        for id in ids {
            if let Some(result) = self.try_reap_one(id) {
                printer.handle_error(result);
            }
        }
    }

    /**
    Block calling thread until specified thread has exited. Returns the command's own
    result, so that a failing command actually propagates to the caller instead of only
    ever being printed and discarded here.
    */
    pub fn join_one(&self, id: TaskId) -> CrushResult<()> {
        let mut data = self.data.lock();
        let mut thread_idx = None;
        for idx in 0..data.threads.len() {
            if data.threads[idx].handle.id() == id {
                thread_idx = Some(idx);
                break;
            }
        }
        if let Some(idx) = thread_idx {
            let h = data.threads.remove(idx);
            drop(data);

            match h.handle.join() {
                Ok(Either::Left(res)) => return res,
                Ok(Either::Right(m)) => match m {
                    StreamControlMessage::Terminate => {}
                    StreamControlMessage::Pause => {
                        let mut data = self.data.lock();
                        data.threads.push(h);
                    }
                    StreamControlMessage::Resume | StreamControlMessage::ResumeForeground => {}
                },
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    /// Like `try_join_one`, but used only by `reap`'s own unscoped sweep: never touches
    /// the control channel at all, only the thread's real result (see
    /// `InterruptibleJoinHandle::try_recv_result`'s own doc comment for why that
    /// distinction matters here specifically -- `try_join_one`'s destructive peek at a
    /// stale `Terminate`/`Resume` message is correct for a caller specifically
    /// interested in this one thread, but would silently and permanently throw that
    /// message away for a thread `reap` is only speculatively checking on, one that may
    /// never produce a real result at all).
    fn try_reap_one(&self, id: TaskId) -> Option<CrushResult<()>> {
        let mut data = self.data.lock();
        let idx = (0..data.threads.len()).find(|&idx| data.threads[idx].handle.id() == id)?;
        let result = data.threads[idx].handle.try_recv_result()?;
        data.threads.remove(idx);
        Some(result)
    }

    /// Non-blocking: if `id`'s thread has *already* finished (a real result, not just a
    /// job-control message), removes and returns its result; a `Pause` control message
    /// is handled exactly as `join_one` handles it (left registered, for the same
    /// pause/resume machinery to find later) and, like anything still running, reported
    /// back as `None`. Never blocks and never touches any thread other than `id`.
    pub fn try_join_one(&self, id: TaskId) -> Option<CrushResult<()>> {
        let mut data = self.data.lock();
        let idx = (0..data.threads.len()).find(|&idx| data.threads[idx].handle.id() == id)?;
        match data.threads[idx].handle.try_join() {
            None => None,
            Some(Ok(Either::Left(res))) => {
                data.threads.remove(idx);
                Some(res)
            }
            Some(Ok(Either::Right(StreamControlMessage::Pause))) => None,
            Some(Ok(Either::Right(_))) => None,
            Some(Err(err)) => {
                data.threads.remove(idx);
                Some(Err(err))
            }
        }
    }

    /// Like `try_join_one`, but polls for a bounded time (in short, fixed steps)
    /// before giving up and reporting `None` -- for a caller that wants to `detach`
    /// (see that method) rather than block indefinitely once it knows there's no
    /// point waiting any longer, but where a single, immediate `try_join_one` check
    /// is too eager: confirmed directly that checking right after the real external
    /// process a thread like this is draining has already exited isn't enough of a
    /// margin on its own -- the thread doing the draining (a pool worker, see
    /// `ThreadPool`'s own doc comment) may not have even been scheduled to pick up
    /// its task yet, well under normal, healthy conditions with nothing stuck at
    /// all. Confirmed directly again at 200ms: that margin, while generous under
    /// light load, was not generous enough under this test suite's own full, ~260-way
    /// parallelism (real pool-worker scheduling delay, not a stuck/orphaned case,
    /// intermittently exceeded it) -- 2s is still imperceptible next to any real
    /// external command `timeit` would ever meaningfully measure, while leaving far
    /// more headroom for scheduling contention, and is still nothing next to the
    /// genuinely stuck case (an orphaned descendant holding a pipe open indefinitely)
    /// this exists to not wait out.
    pub fn join_one_briefly(&self, id: TaskId) -> Option<CrushResult<()>> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if let Some(result) = self.try_join_one(id) {
                return Some(result);
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            thread::sleep(std::time::Duration::from_millis(5));
        }
    }

    fn thread_ids_for_job(&self, job_id: JobId) -> Vec<TaskId> {
        let data = self.data.lock();
        data.threads
            .iter()
            .filter(|t| !t.detached && t.job_id == job_id)
            .map(|t| t.handle.id())
            .collect()
    }

    /// Block the calling thread until every thread currently tracked under `job_id` has
    /// exited. There's no need to keep watching for new ones to appear here: by the
    /// time a caller has a reason to call this, `job_id`'s own `Job::eval` has already
    /// returned, so no further thread can still be spawned under it. Every one of them
    /// still gets joined even after finding a real error, so none of them leak, but
    /// only the first real (non-benign-`SendError`) error found is returned -- the same
    /// single-error contract `join_one` has for one thread, just widened to cover every
    /// stage of a job (a 5-stage pipeline can have up to 5 of these) instead of one
    /// specific thread.
    pub fn join_job(&self, job_id: JobId) -> CrushResult<()> {
        let mut first_error = None;
        for id in self.thread_ids_for_job(job_id) {
            if let Err(e) = self.join_one(id) {
                if !e.is_send_disconnected() && first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Like `join_job`, but never blocks: only touches threads under `job_id` that have
    /// *already* finished, leaving any still-running ones exactly as they were for a
    /// later `join_job`/`try_join_job` call to find. Safe to call speculatively on a job
    /// another caller might still be responsible for: unlike a broader sweep (there is
    /// deliberately no "reap whatever else has exited too, for any job" variant of
    /// this), it can never remove a thread under a *different* job_id out from under a
    /// caller who's about to `join_job` it for a real error -- which is exactly what
    /// made an earlier version of this cleanup (a plain global `reap()` call in the same
    /// spots) unsafe: `reap()` has no way to leave a specific still-wanted job's threads
    /// alone, so it could -- and demonstrably did -- silently swallow a real command
    /// failure by printing (rather than propagating) whichever thread it happened to
    /// reap first, including ones a concurrently-running `join_job`/`join_one` was about
    /// to legitimately claim.
    pub fn try_join_job(&self, job_id: JobId) -> CrushResult<()> {
        let mut first_error = None;
        for id in self.thread_ids_for_job(job_id) {
            if let Some(Err(e)) = self.try_join_one(id) {
                if !e.is_send_disconnected() && first_error.is_none() {
                    first_error = Some(e);
                }
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub fn current_threads(&self) -> CrushResult<Vec<ThreadDescription>> {
        let data = self.data.lock();
        let res = Ok(data
            .threads
            .iter()
            .map(|t| ThreadDescription {
                name: t.handle.name().clone().unwrap_or("<unnamed>".to_string()),
                creation_time: t.creation_time.with_timezone(&Local),
                job_id: t.job_id,
                command_id: t.command_id,
            })
            .collect());
        res
    }
}
