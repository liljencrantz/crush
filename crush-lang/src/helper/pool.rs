//! Keeping helper processes running: a `HelperPool` per validation pass, one
//! process-wide pool for the interactive session (which also caches highlighting
//! replies), and `HelperAccess`, which picks the right pool for each caller. See "Who
//! starts helpers, and how long they live" in
//! `docs/superpowers/specs/2026-12-15-native-command-helpers-design.md`.

use crate::lang::errors::{CrushError, CrushResult, crush_error_type_from_code};
use crate::lang::helper::client::{COMPLETE_TIMEOUT, HelperClient, HelperOutcome, PendingReply};
use crate::lang::helper::protocol::HelperRequest;
use crate::lang::value::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant};

/// After this many times a pool has found a path's helper dead, it stops using that
/// helper for the rest of its life.
pub const MAX_KILLS: usize = 2;

type Starter = Box<dyn Fn(&Path) -> CrushResult<Arc<HelperClient>> + Send + Sync>;
type WarningSink = Arc<dyn Fn(String) + Send + Sync>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

#[derive(Default)]
struct PathState {
    client: Option<Arc<HelperClient>>,
    /// A thread is running the starter for this path; others wait for it.
    starting: bool,
    kills: usize,
    disabled: bool,
    warned_start_failure: bool,
}

/// A reply kept for highlighting. `CrushError` isn't `Clone`, so an error is kept as
/// its type name and message and rebuilt each time it's handed out.
enum Stored {
    Value(Value),
    Error { code: String, message: String },
}

impl Stored {
    fn new(reply: CrushResult<Value>) -> Stored {
        match reply {
            Ok(v) => Stored::Value(v),
            Err(e) => Stored::Error {
                code: e.error_type().type_name(),
                message: e.message(),
            },
        }
    }

    fn get(&self) -> CrushResult<Value> {
        match self {
            Stored::Value(v) => Ok(v.clone()),
            Stored::Error { code, message } => Err(CrushError::from(crush_error_type_from_code(
                code,
                message.clone(),
            ))),
        }
    }
}

/// A highlighting request sent and not yet answered. `key` is `None` for a request
/// that can't be cached; its reply is discarded.
struct InFlight {
    key: Option<Vec<u8>>,
    pending: PendingReply,
    sent: Instant,
}

/// Highlighting state for one (path, command). At most one request is in flight at a
/// time, so a helper that stops answering (or stops reading) gets at most one unread
/// request per command between give-ups, and `send` can't fill its stdin pipe.
///
/// There is no stored "next" request: while one is in flight, a lookup for other text
/// only records that text's key in `wanted`. When the in-flight reply arrives, its hook
/// asks for a redraw, and the redraw's lookup brings the newest request with it and
/// sends that. A give-up happens inside a lookup, which then sends its own request.
/// So a hung request while the user is idle (no lookups) is only given up on at the
/// next lookup; until then it only makes the highlighting stale, never blocks it.
#[derive(Default)]
struct Tracked {
    /// The key of the most recent lookup; only a reply for this key is kept.
    wanted: Option<Vec<u8>>,
    /// The latest reply kept, and its key.
    reply: Option<(Vec<u8>, Stored)>,
    in_flight: Option<InFlight>,
    /// A lookup has decided to send and is doing so with no lock held.
    sending: bool,
}

impl Tracked {
    /// Collects the in-flight request's reply if it has arrived, or gives up on it
    /// (counting a timeout on its client) once it is older than `timeout`.
    fn collect(&mut self, timeout: Duration) {
        let Some(in_flight) = &self.in_flight else {
            return;
        };
        let outcome = match in_flight.pending.try_get() {
            Some(outcome) => outcome,
            None if in_flight.sent.elapsed() >= timeout => in_flight.pending.give_up(),
            None => return,
        };
        let in_flight = self.in_flight.take().unwrap();
        if let (HelperOutcome::Reply(reply), Some(key)) = (outcome, in_flight.key) {
            if self.wanted.as_ref() == Some(&key) {
                self.reply = Some((key, Stored::new(reply)));
            }
        }
    }
}

struct Inner {
    starter: Starter,
    paths: Mutex<HashMap<PathBuf, PathState>>,
    /// Signalled whenever a path stops `starting`.
    started: Condvar,
    highlights: Mutex<HashMap<(PathBuf, String), Tracked>>,
    /// How old an unanswered highlighting request may get before it is given up on.
    highlight_timeout: Mutex<Duration>,
    sink: Mutex<WarningSink>,
    /// Called once a background start has a running helper: highlighting got no
    /// answer while it started, and no reply will arrive to ask for a redraw.
    /// `request_redraw` outside tests.
    redraw_on_start: Arc<dyn Fn() + Send + Sync>,
    closed: AtomicBool,
}

/// Resets `starting` (and wakes the waiters) even if the starter panics.
struct StartingGuard<'a> {
    inner: &'a Inner,
    path: &'a Path,
}

impl Drop for StartingGuard<'_> {
    fn drop(&mut self) {
        if let Some(state) = lock(&self.inner.paths).get_mut(self.path) {
            state.starting = false;
        }
        self.inner.started.notify_all();
    }
}

impl Inner {
    fn warn(&self, message: String) {
        let sink = lock(&self.sink).clone();
        sink(message);
    }

    fn disabled_message(path: &Path, failures: usize) -> String {
        format!(
            "The helper `{}` has failed or died {} times; it won't be used again",
            path.display(),
            failures
        )
    }

    /// If the path's client is dead, moves it to `dead` (to be dropped without the lock
    /// held) and counts a kill. Returns the warning to give if this disabled the path.
    fn reap(
        state: &mut PathState,
        path: &Path,
        dead: &mut Vec<Arc<HelperClient>>,
    ) -> Option<String> {
        if !state.client.as_ref().is_some_and(|c| c.is_dead()) {
            return None;
        }
        dead.extend(state.client.take());
        state.kills += 1;
        if state.kills >= MAX_KILLS {
            state.disabled = true;
            return Some(Inner::disabled_message(path, state.kills));
        }
        None
    }

    fn running(&self, path: &Path) -> Option<Arc<HelperClient>> {
        let mut dead = Vec::new();
        let (client, warning) = match lock(&self.paths).get_mut(path) {
            None => (None, None),
            Some(state) => {
                let warning = Inner::reap(state, path, &mut dead);
                (state.client.clone(), warning)
            }
        };
        drop(dead);
        if let Some(w) = warning {
            self.warn(w);
        }
        client
    }

    fn get_or_start(&self, path: &Path) -> Option<Arc<HelperClient>> {
        if self.closed.load(Ordering::SeqCst) {
            return None;
        }
        let mut dead = Vec::new();
        let mut warning = None;
        let found = {
            let mut paths = lock(&self.paths);
            loop {
                let state = paths.entry(path.to_path_buf()).or_default();
                if let Some(w) = Inner::reap(state, path, &mut dead) {
                    warning = Some(w);
                }
                if state.disabled {
                    break Some(None);
                }
                if let Some(c) = &state.client {
                    break Some(Some(c.clone()));
                }
                if !state.starting {
                    state.starting = true;
                    break None;
                }
                paths = match self.started.wait(paths) {
                    Ok(g) => g,
                    Err(p) => p.into_inner(),
                };
            }
        };
        drop(dead);
        if let Some(w) = warning {
            self.warn(w);
        }
        if let Some(result) = found {
            return result;
        }

        let guard = StartingGuard { inner: self, path };
        let result = match (self.starter)(path) {
            Ok(client) => {
                // `closed` is checked under the paths lock, which `shutdown_all` takes
                // after setting it, so a client is either installed before
                // `shutdown_all` collects the clients or not installed at all.
                let installed = {
                    let mut paths = lock(&self.paths);
                    if self.closed.load(Ordering::SeqCst) {
                        false
                    } else {
                        paths.entry(path.to_path_buf()).or_default().client = Some(client.clone());
                        true
                    }
                };
                if installed {
                    Some(client)
                } else {
                    client.shutdown();
                    None
                }
            }
            Err(e) => {
                // A failed start counts like a kill, so a broken helper is tried at
                // most `MAX_KILLS` times per pool rather than on every keystroke.
                let (first, disabled) = {
                    let mut paths = lock(&self.paths);
                    let state = paths.entry(path.to_path_buf()).or_default();
                    state.kills += 1;
                    let disabled = state.kills >= MAX_KILLS && !state.disabled;
                    if disabled {
                        state.disabled = true;
                    }
                    (
                        !std::mem::replace(&mut state.warned_start_failure, true),
                        disabled,
                    )
                };
                if first {
                    self.warn(format!(
                        "The helper `{}` failed to start: {}",
                        path.display(),
                        e.message()
                    ));
                }
                if disabled {
                    self.warn(Inner::disabled_message(path, MAX_KILLS));
                }
                None
            }
        };
        drop(guard);
        result
    }

    /// Closes the pool, so nothing is started in it again, and shuts every helper down.
    fn shutdown_all(&self) {
        self.closed.store(true, Ordering::SeqCst);
        let clients: Vec<Arc<HelperClient>> = lock(&self.paths)
            .values_mut()
            .filter_map(|s| s.client.take())
            .collect();
        lock(&self.highlights).clear();
        for client in clients {
            client.shutdown();
        }
    }
}

/// The helper processes started for one purpose -- a validation pass, or the
/// interactive session -- at most one per helper path. Dropping it shuts them down.
pub struct HelperPool {
    inner: Arc<Inner>,
}

impl HelperPool {
    /// A pool that starts real helper processes.
    pub fn new() -> HelperPool {
        HelperPool::with_starter(Box::new(|path: &Path| HelperClient::start(path)))
    }

    /// A pool that gets its clients from `starter` instead (for tests).
    pub fn with_starter(starter: Starter) -> HelperPool {
        HelperPool {
            inner: Arc::new(Inner {
                starter,
                paths: Mutex::new(HashMap::new()),
                started: Condvar::new(),
                highlights: Mutex::new(HashMap::new()),
                highlight_timeout: Mutex::new(COMPLETE_TIMEOUT),
                sink: Mutex::new(Arc::new(|message: String| eprintln!("{}", message))),
                redraw_on_start: Arc::new(request_redraw),
                closed: AtomicBool::new(false),
            }),
        }
    }

    /// Where the pool's warnings go (a helper that failed to start, or was disabled).
    /// By default they're written to stderr.
    pub fn set_warning_sink(&self, sink: Box<dyn Fn(String) + Send + Sync>) {
        *lock(&self.inner.sink) = Arc::from(sink);
    }

    /// The live helper for `path`, if one is running. Never starts one.
    pub fn running(&self, path: &Path) -> Option<Arc<HelperClient>> {
        self.inner.running(path)
    }

    /// Whether `path` has been disabled in this pool: its helper failed or died
    /// `MAX_KILLS` times, and won't be started again for the pool's life.
    pub fn is_disabled(&self, path: &Path) -> bool {
        lock(&self.inner.paths).get(path).is_some_and(|s| s.disabled)
    }

    /// The live helper for `path`, starting it if needed. A dead helper is replaced,
    /// and counts as a kill; after `MAX_KILLS` kills the path is disabled for the
    /// pool's life (with one warning) and this returns `None` without starting anything.
    /// A failed start also returns `None`, warning the first time, and counts as a kill.
    pub fn get_or_start(&self, path: &Path) -> Option<Arc<HelperClient>> {
        self.inner.get_or_start(path)
    }

    /// Starts the helper for `path` on another thread, unless it's running, being
    /// started, or disabled. Returns immediately. Once started, asks for a redraw,
    /// so a line highlighted while the helper was starting gets asked about.
    pub fn start_in_background(&self, path: &Path) {
        if let Some(state) = lock(&self.inner.paths).get(path) {
            if state.disabled
                || state.starting
                || state.client.as_ref().is_some_and(|c| !c.is_dead())
            {
                return;
            }
        }
        let inner = self.inner.clone();
        let path = path.to_path_buf();
        let _ = std::thread::Builder::new()
            .name("helper-pool:start".to_string())
            .spawn(move || {
                // No pool lock is held once `get_or_start` returns.
                if inner.get_or_start(&path).is_some() {
                    (inner.redraw_on_start)();
                }
            });
    }

    /// Shuts every helper in the pool down and closes the pool: nothing is started in
    /// it afterwards, not even by a background start already under way.
    pub fn shutdown_all(&self) {
        self.inner.shutdown_all();
    }

    /// Replaces `request_redraw` as what a finished background start calls, so a
    /// test needn't touch the process-wide redraw hook. Only before the pool is shared.
    #[cfg(test)]
    fn set_redraw_on_start(&mut self, redraw: Arc<dyn Fn() + Send + Sync>) {
        Arc::get_mut(&mut self.inner).unwrap().redraw_on_start = redraw;
    }

    #[cfg(test)]
    fn set_highlight_timeout(&self, timeout: Duration) {
        *lock(&self.inner.highlight_timeout) = timeout;
    }

    /// For highlighting: the latest reply received for a request with the same
    /// `HelperRequest::key()` as `request`, or `None`. Never waits for a helper.
    ///
    /// At most one request per (path, command) is in flight. If none is, and the
    /// helper is already running, `request` is sent with a hook that asks for a redraw
    /// when its reply arrives; while one is, nothing is sent (see `Tracked`). A request
    /// unanswered for `COMPLETE_TIMEOUT` is given up on, which counts as a timeout on
    /// its client, so a helper that stops answering is killed after
    /// `MAX_CONSECUTIVE_TIMEOUTS` of them. A request whose key is `None` is sent the
    /// same way but its reply is never kept. Only the reply for the most recently
    /// looked-up key is kept.
    pub fn highlight_lookup(
        &self,
        path: &Path,
        request: &HelperRequest,
    ) -> Option<CrushResult<Value>> {
        let slot = (path.to_path_buf(), request.command.clone());
        let key = request.key();
        let timeout = *lock(&self.inner.highlight_timeout);
        {
            let mut highlights = lock(&self.inner.highlights);
            let tracked = highlights.entry(slot.clone()).or_default();
            tracked.wanted = key.clone();
            tracked.collect(timeout);
            match (&tracked.reply, &key) {
                (Some((k, stored)), Some(key)) if k == key => return Some(stored.get()),
                (Some(_), _) => tracked.reply = None,
                _ => {}
            }
            if tracked.sending || tracked.in_flight.is_some() {
                return None;
            }
            tracked.sending = true;
        }
        // Sent with no pool lock held. `sending` keeps any other lookup for this
        // (path, command) from sending meanwhile.
        let pending = self.running(path).map(|client| {
            client.send_with_hook(
                &request.command,
                request.arguments.clone(),
                request.kind.clone(),
                Box::new(request_redraw),
            )
        });
        let mut highlights = lock(&self.inner.highlights);
        let tracked = highlights.entry(slot).or_default();
        tracked.sending = false;
        tracked.in_flight = pending.map(|pending| InFlight {
            key,
            pending,
            sent: Instant::now(),
        });
        None
    }
}

impl Drop for HelperPool {
    fn drop(&mut self) {
        self.inner.shutdown_all();
    }
}

static SESSION: OnceLock<HelperPool> = OnceLock::new();
static REDRAW: Mutex<Option<Arc<dyn Fn() + Send + Sync>>> = Mutex::new(None);

/// Creates the interactive session's pool. Idempotent.
pub fn enable_session_helpers() {
    SESSION.get_or_init(HelperPool::new);
}

/// The interactive session's pool; `None` unless `enable_session_helpers` was called.
pub fn session_pool() -> Option<&'static HelperPool> {
    SESSION.get()
}

/// Sets what `request_redraw` does: ask the line editor to redraw.
///
/// The hook runs on a helper client's reader thread, while that thread could be
/// reading the next reply. It must only signal the editor (e.g. wake it or queue a
/// repaint) and return; it must never call into a pool, do a highlight lookup itself,
/// or block.
pub fn set_redraw_hook(hook: Box<dyn Fn() + Send + Sync>) {
    *lock(&REDRAW) = Some(Arc::from(hook));
}

/// Calls the redraw hook, if one is set. Runs on a helper client's reader thread.
pub fn request_redraw() {
    let hook = lock(&REDRAW).clone();
    if let Some(hook) = hook {
        hook();
    }
}

/// Which helpers a caller may use, and whether it may start one.
pub enum HelperAccess<'a> {
    /// A validation pass: the session's running helper if any, otherwise the pass's
    /// own, started if needed -- unless the session has disabled the helper, which
    /// then isn't used at all.
    Validation(&'a HelperPool),
    /// Only a session helper that's already running.
    RunningOnly,
    /// Highlighting: a running session helper; if there is none, one is started in the
    /// background and this time the caller gets `None`.
    Highlight,
}

impl HelperAccess<'_> {
    pub fn client(&self, path: &Path) -> Option<Arc<HelperClient>> {
        self.client_in(session_pool(), path)
    }

    /// `client`, with the session pool passed in.
    fn client_in(&self, session: Option<&HelperPool>, path: &Path) -> Option<Arc<HelperClient>> {
        match self {
            HelperAccess::Validation(pass) => {
                if let Some(session) = session {
                    if let Some(client) = session.running(path) {
                        return Some(client);
                    }
                    if session.is_disabled(path) {
                        return None;
                    }
                }
                pass.get_or_start(path)
            }
            HelperAccess::RunningOnly => session?.running(path),
            HelperAccess::Highlight => {
                let session = session?;
                let client = session.running(path);
                if client.is_none() {
                    session.start_in_background(path);
                }
                client
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::errors::{data_error, error};
    use crate::lang::helper::client::MAX_CONSECUTIVE_TIMEOUTS;
    use crate::lang::helper::protocol::{HelperArgument, HelperRequestKind, Knowledge, PipeInput};
    use crate::lang::helper::serve::{Responder, serve_on};
    use crossbeam::channel::{Receiver, unbounded};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    const LONG: Duration = Duration::from_secs(5);

    fn pipes() -> ((UnixStream, UnixStream), (UnixStream, UnixStream)) {
        let (client_write, helper_read) = UnixStream::pair().unwrap();
        let (helper_write, client_read) = UnixStream::pair().unwrap();
        ((client_write, client_read), (helper_read, helper_write))
    }

    struct Fake {
        pool: HelperPool,
        starts: Arc<AtomicUsize>,
        /// Receives one message each time a fake helper's `serve_on` returns.
        ended: Receiver<()>,
        warnings: Arc<Mutex<Vec<String>>>,
        /// How long each start takes.
        delay: Arc<Mutex<Duration>>,
    }

    fn fake(handler: impl Fn(HelperRequest, Responder) + Send + Sync + 'static) -> Fake {
        let handler = Arc::new(handler);
        let starts = Arc::new(AtomicUsize::new(0));
        let (ended_tx, ended) = unbounded();
        let s = starts.clone();
        let delay = Arc::new(Mutex::new(Duration::ZERO));
        let d = delay.clone();
        let pool = HelperPool::with_starter(Box::new(move |_path: &Path| {
            s.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(*d.lock().unwrap());
            let ((cw, cr), (hr, hw)) = pipes();
            let h = handler.clone();
            let tx = ended_tx.clone();
            std::thread::spawn(move || {
                let _ = serve_on(hr, hw, move |req, resp| h(req, resp));
                let _ = tx.send(());
            });
            HelperClient::from_streams(Box::new(cw), Box::new(cr), None)
        }));
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let w = warnings.clone();
        pool.set_warning_sink(Box::new(move |m| w.lock().unwrap().push(m)));
        Fake {
            pool,
            starts,
            ended,
            warnings,
            delay,
        }
    }

    fn path() -> &'static Path {
        Path::new("/fake/helper")
    }

    fn request(text: &str) -> HelperRequest {
        HelperRequest {
            id: 0,
            command: "cmd".to_string(),
            arguments: vec![HelperArgument {
                name: None,
                knowledge: Knowledge::Value(Value::from(text)),
            }],
            kind: HelperRequestKind::Output {
                input: PipeInput::None,
                receiver: None,
            },
        }
    }

    fn text_of(req: &HelperRequest) -> String {
        match &req.arguments[0].knowledge {
            Knowledge::Value(v) => v.to_string(),
            _ => panic!("expected a value"),
        }
    }

    fn kill(client: &HelperClient) {
        for _ in 0..MAX_CONSECUTIVE_TIMEOUTS {
            let p = client.send("hang", vec![], request("x").kind);
            assert!(matches!(
                p.wait(Duration::from_millis(20)),
                HelperOutcome::TimedOut
            ));
        }
        assert!(client.is_dead());
    }

    fn poll<T>(mut f: impl FnMut() -> Option<T>) -> T {
        let start = Instant::now();
        loop {
            if let Some(v) = f() {
                return v;
            }
            assert!(start.elapsed() < LONG, "timed out polling");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn one_process_per_path() {
        let f = fake(|_, _| {});
        let a = f.pool.get_or_start(path()).unwrap();
        let b = f.pool.get_or_start(path()).unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        assert_eq!(f.starts.load(Ordering::SeqCst), 1);
        // Concurrent callers, released together while the start is slow, all get the
        // one client.
        *f.delay.lock().unwrap() = Duration::from_millis(100);
        let barrier = std::sync::Barrier::new(4);
        let clients: Vec<Arc<HelperClient>> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    s.spawn(|| {
                        barrier.wait();
                        f.pool.get_or_start(Path::new("/other")).unwrap()
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        assert!(clients.iter().all(|c| Arc::ptr_eq(c, &clients[0])));
        assert_eq!(f.starts.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn running_never_starts() {
        let f = fake(|_, _| {});
        assert!(f.pool.running(path()).is_none());
        assert_eq!(f.starts.load(Ordering::SeqCst), 0);
        let started = f.pool.get_or_start(path()).unwrap();
        assert!(Arc::ptr_eq(&f.pool.running(path()).unwrap(), &started));
        assert_eq!(f.starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_helper_killed_twice_is_disabled() {
        let f = fake(|_, _| {});
        let first = f.pool.get_or_start(path()).unwrap();
        kill(&first);
        let second = f.pool.get_or_start(path()).unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert_eq!(f.starts.load(Ordering::SeqCst), 2);
        kill(&second);
        assert!(f.pool.get_or_start(path()).is_none());
        assert!(f.pool.get_or_start(path()).is_none());
        assert!(f.pool.running(path()).is_none());
        // Disabled: this returns without spawning anything.
        f.pool.start_in_background(path());
        assert_eq!(f.starts.load(Ordering::SeqCst), 2);
        let warnings = f.warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1, "{:?}", warnings);
        assert!(warnings[0].contains("/fake/helper"), "{}", warnings[0]);
    }

    #[test]
    fn a_helper_that_fails_to_start_is_tried_max_kills_times() {
        let calls = Arc::new(AtomicUsize::new(0));
        let c = calls.clone();
        let pool = HelperPool::with_starter(Box::new(move |_: &Path| {
            c.fetch_add(1, Ordering::SeqCst);
            error("no such helper")
        }));
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let w = warnings.clone();
        pool.set_warning_sink(Box::new(move |m| w.lock().unwrap().push(m)));
        for _ in 0..(MAX_KILLS + 2) {
            assert!(pool.get_or_start(path()).is_none());
        }
        pool.start_in_background(path());
        assert_eq!(calls.load(Ordering::SeqCst), MAX_KILLS);
        let warnings = warnings.lock().unwrap();
        // One for the failure, one for disabling the path.
        assert_eq!(warnings.len(), 2, "{:?}", warnings);
        assert!(warnings[0].contains("no such helper"), "{}", warnings[0]);
        assert!(
            warnings[1].contains("won't be used again"),
            "{}",
            warnings[1]
        );
    }

    #[test]
    fn dropping_the_pool_shuts_helpers_down() {
        let f = fake(|_, _| {});
        let held = f.pool.get_or_start(path()).unwrap();
        assert!(f.ended.try_recv().is_err());
        drop(f.pool);
        f.ended.recv_timeout(LONG).unwrap();
        assert!(held.is_dead());
    }

    /// At shell exit the session pool (a never-dropped static) is shut down; a
    /// background start still under way must not install a helper afterwards.
    #[test]
    fn shutdown_all_closes_the_pool_even_for_a_start_under_way() {
        let f = fake(|_, _| {});
        *f.delay.lock().unwrap() = Duration::from_millis(200);
        f.pool.start_in_background(path());
        poll(|| (f.starts.load(Ordering::SeqCst) == 1).then_some(()));
        f.pool.shutdown_all();
        // The start finishes; its helper is shut down rather than kept.
        f.ended.recv_timeout(LONG).unwrap();
        assert!(f.pool.running(path()).is_none());
        // Nothing is started in a closed pool.
        assert!(f.pool.get_or_start(path()).is_none());
        f.pool.start_in_background(path());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(f.starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn start_in_background_starts_once() {
        let f = fake(|_, _| {});
        *f.delay.lock().unwrap() = Duration::from_millis(50);
        for _ in 0..3 {
            f.pool.start_in_background(path());
        }
        poll(|| f.pool.running(path()));
        // Running: this returns without spawning anything.
        f.pool.start_in_background(path());
        assert_eq!(f.starts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_background_start_asks_for_a_redraw_once_started() {
        let mut f = fake(|_, _| {});
        let (tx, redraws) = unbounded::<()>();
        f.pool.set_redraw_on_start(Arc::new(move || {
            let _ = tx.send(());
        }));
        f.pool.start_in_background(path());
        redraws.recv_timeout(LONG).unwrap();
        // The helper was running by the time the redraw was asked for.
        assert!(f.pool.running(path()).is_some());
        assert!(redraws.try_recv().is_err());
        // A start that fails asks for nothing.
        let mut failing = HelperPool::with_starter(Box::new(|_: &Path| error("no such helper")));
        failing.set_warning_sink(Box::new(|_| {}));
        let (tx, redraws) = unbounded::<()>();
        failing.set_redraw_on_start(Arc::new(move || {
            let _ = tx.send(());
        }));
        failing.start_in_background(path());
        assert!(redraws.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn validation_access_starts_in_the_pass_pool() {
        // No test enables the session pool, so these see none.
        let f = fake(|_, _| {});
        assert!(HelperAccess::RunningOnly.client(path()).is_none());
        assert!(HelperAccess::Validation(&f.pool).client(path()).is_some());
        assert!(HelperAccess::RunningOnly.client(path()).is_none());
        assert_eq!(f.starts.load(Ordering::SeqCst), 1);
    }

    /// Once the session has disabled a helper, validation doesn't start a fresh one in
    /// its own pass pool on every Enter.
    #[test]
    fn validation_skips_a_helper_the_session_disabled() {
        let session = fake(|_, _| {});
        let pass = fake(|_, _| {});
        let access = HelperAccess::Validation(&pass.pool);
        // A running session helper is used, and the pass starts none.
        let running = session.pool.get_or_start(path()).unwrap();
        assert!(Arc::ptr_eq(&access.client_in(Some(&session.pool), path()).unwrap(), &running));
        assert_eq!(pass.starts.load(Ordering::SeqCst), 0);
        // Killed once: not disabled yet, so the pass starts its own.
        kill(&running);
        assert!(access.client_in(Some(&session.pool), path()).is_some());
        assert!(!session.pool.is_disabled(path()));
        assert_eq!(pass.starts.load(Ordering::SeqCst), 1);
        // Killed twice: disabled in the session, so validation uses no helper at all.
        kill(&session.pool.get_or_start(path()).unwrap());
        assert!(session.pool.get_or_start(path()).is_none());
        assert!(session.pool.is_disabled(path()));
        let other = fake(|_, _| {});
        assert!(
            HelperAccess::Validation(&other.pool)
                .client_in(Some(&session.pool), path())
                .is_none()
        );
        assert_eq!(other.starts.load(Ordering::SeqCst), 0);
        // Without a session, the pass pool is used as before.
        assert!(
            HelperAccess::Validation(&other.pool)
                .client_in(None, path())
                .is_some()
        );
    }

    #[test]
    fn highlight_lookup_returns_the_latest_reply_for_the_same_key() {
        let requests = Arc::new(AtomicUsize::new(0));
        let r = requests.clone();
        let f = fake(move |req, resp| {
            r.fetch_add(1, Ordering::SeqCst);
            let text = text_of(&req);
            if text == "bad" {
                resp.reply(data_error("bad text"));
            } else {
                resp.reply(Ok(Value::from(text.as_str())));
            }
        });
        // Nothing is sent while the helper isn't running.
        assert!(f.pool.highlight_lookup(path(), &request("a")).is_none());
        f.pool.get_or_start(path()).unwrap();
        let reply = poll(|| f.pool.highlight_lookup(path(), &request("a")));
        assert_eq!(reply.unwrap().to_string(), "a");
        // The stored reply is handed out again, without another request.
        let again = f.pool.highlight_lookup(path(), &request("a")).unwrap();
        assert_eq!(again.unwrap().to_string(), "a");
        assert_eq!(requests.load(Ordering::SeqCst), 1);
        // An error reply is kept too.
        let bad = poll(|| f.pool.highlight_lookup(path(), &request("bad")));
        assert!(bad.err().unwrap().message().contains("bad text"));
        let bad = f.pool.highlight_lookup(path(), &request("bad")).unwrap();
        assert!(bad.err().unwrap().message().contains("bad text"));
        assert_eq!(requests.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn highlight_lookup_never_waits_for_a_helper() {
        // Never replies; just drops the responder.
        let f = fake(|_, _| {});
        f.pool.get_or_start(path()).unwrap();
        for i in 0..20 {
            let r = request(&format!("k{}", i));
            let start = Instant::now();
            assert!(f.pool.highlight_lookup(path(), &r).is_none());
            assert!(
                start.elapsed() < Duration::from_millis(10),
                "lookup {} took {:?}",
                i,
                start.elapsed()
            );
        }
    }

    #[test]
    fn a_reply_for_an_older_key_is_dropped() {
        let (tx, rx) = unbounded::<(String, Responder)>();
        let f = fake(move |req, resp| {
            let _ = tx.send((text_of(&req), resp));
        });
        f.pool.get_or_start(path()).unwrap();
        assert!(f.pool.highlight_lookup(path(), &request("a")).is_none());
        // "a" is in flight, so "b" is not sent yet.
        assert!(f.pool.highlight_lookup(path(), &request("b")).is_none());
        let (ta, ra) = rx.recv_timeout(LONG).unwrap();
        assert_eq!(ta, "a");
        ra.reply(Ok(Value::from("a")));
        // Once "a"'s reply is in, a lookup sends "b" -- the very next request the
        // helper sees -- and never hands out "a"'s reply for it.
        let (tb, rb) = poll(|| {
            assert!(f.pool.highlight_lookup(path(), &request("b")).is_none());
            rx.try_recv().ok()
        });
        assert_eq!(tb, "b");
        rb.reply(Ok(Value::from("b")));
        let reply = poll(|| f.pool.highlight_lookup(path(), &request("b")));
        assert_eq!(reply.unwrap().to_string(), "b");
        // "a"'s reply wasn't kept: asking for it again sends it again.
        assert!(f.pool.highlight_lookup(path(), &request("a")).is_none());
        let (again, _) = rx.recv_timeout(LONG).unwrap();
        assert_eq!(again, "a");
    }

    #[test]
    fn a_hung_helper_gets_one_request_at_a_time_and_give_ups_kill_it() {
        let (tx, rx) = unbounded::<String>();
        // Never replies; keeps reading.
        let f = fake(move |req, _resp| {
            let _ = tx.send(format!("{}:{}", req.command, text_of(&req)));
        });
        let client = f.pool.get_or_start(path()).unwrap();
        f.pool.set_highlight_timeout(LONG * 100);
        for i in 0..20 {
            let r = request(&format!("k{}", i));
            assert!(f.pool.highlight_lookup(path(), &r).is_none());
        }
        // A request for another command is its own slot, so it is sent; requests are
        // read in order, so seeing it means nothing else was written before it.
        let mut other = request("o");
        other.command = "other".to_string();
        assert!(f.pool.highlight_lookup(path(), &other).is_none());
        assert_eq!(rx.recv_timeout(LONG).unwrap(), "cmd:k0");
        assert_eq!(rx.recv_timeout(LONG).unwrap(), "other:o");

        // Every lookup now finds the in-flight request too old, gives up on it (a
        // timeout on the client) and sends its own. The third give-up in a row kills
        // the client; nothing is sent to a dead one.
        f.pool.set_highlight_timeout(Duration::ZERO);
        for i in 0..MAX_CONSECUTIVE_TIMEOUTS {
            assert!(!client.is_dead());
            let r = request(&format!("late{}", i));
            assert!(f.pool.highlight_lookup(path(), &r).is_none());
        }
        assert!(client.is_dead());
        assert!(f.pool.running(path()).is_none());
        for i in 0..(MAX_CONSECUTIVE_TIMEOUTS - 1) {
            assert_eq!(rx.recv_timeout(LONG).unwrap(), format!("cmd:late{}", i));
        }
        f.ended.recv_timeout(LONG).unwrap();
        assert!(rx.try_recv().is_err());
    }
}
