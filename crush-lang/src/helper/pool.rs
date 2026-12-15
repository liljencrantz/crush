//! Keeping helper processes running: a `HelperPool` per validation pass, one
//! process-wide pool for the interactive session (which also caches highlighting
//! replies), and `HelperAccess`, which picks the right pool for each caller. See "Who
//! starts helpers, and how long they live" in
//! `docs/superpowers/specs/2026-12-15-native-command-helpers-design.md`.

use crate::lang::errors::{CrushError, CrushResult, crush_error_type_from_code};
use crate::lang::helper::client::{HelperClient, HelperOutcome, PendingReply};
use crate::lang::helper::protocol::HelperRequest;
use crate::lang::value::Value;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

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

/// The one highlighting request tracked for a (path, command).
struct Tracked {
    key: Vec<u8>,
    pending: Option<PendingReply>,
    reply: Option<Stored>,
}

struct Inner {
    starter: Starter,
    paths: Mutex<HashMap<PathBuf, PathState>>,
    /// Signalled whenever a path stops `starting`.
    started: Condvar,
    highlights: Mutex<HashMap<(PathBuf, String), Tracked>>,
    sink: Mutex<WarningSink>,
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
            return Some(format!(
                "The helper `{}` has died {} times; it won't be used again",
                path.display(),
                state.kills
            ));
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
                if self.closed.load(Ordering::SeqCst) {
                    client.shutdown();
                    None
                } else {
                    lock(&self.paths)
                        .entry(path.to_path_buf())
                        .or_default()
                        .client = Some(client.clone());
                    Some(client)
                }
            }
            Err(e) => {
                let first = {
                    let mut paths = lock(&self.paths);
                    let state = paths.entry(path.to_path_buf()).or_default();
                    !std::mem::replace(&mut state.warned_start_failure, true)
                };
                if first {
                    self.warn(format!(
                        "The helper `{}` failed to start: {}",
                        path.display(),
                        e.message()
                    ));
                }
                None
            }
        };
        drop(guard);
        result
    }

    fn shutdown_all(&self) {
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
                sink: Mutex::new(Arc::new(|message: String| eprintln!("{}", message))),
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

    /// The live helper for `path`, starting it if needed. A dead helper is replaced,
    /// and counts as a kill; after `MAX_KILLS` kills the path is disabled for the
    /// pool's life (with one warning) and this returns `None` without starting anything.
    /// A failed start also returns `None`, warning the first time.
    pub fn get_or_start(&self, path: &Path) -> Option<Arc<HelperClient>> {
        self.inner.get_or_start(path)
    }

    /// Starts the helper for `path` on another thread, unless it's running, being
    /// started, or disabled. Returns immediately.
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
                inner.get_or_start(&path);
            });
    }

    /// Shuts every helper in the pool down. The pool stays usable.
    pub fn shutdown_all(&self) {
        self.inner.shutdown_all();
    }

    /// For highlighting: the latest reply received for a request with the same
    /// `HelperRequest::key()` as `request`. If there is none yet, the request is sent
    /// (once per key, and only if the helper is already running) with a hook that asks
    /// for a redraw when the reply arrives, and this returns `None`. Never waits for a
    /// helper. Only the most recent key per (path, command) is kept.
    pub fn highlight_lookup(
        &self,
        path: &Path,
        request: &HelperRequest,
    ) -> Option<CrushResult<Value>> {
        let slot = (path.to_path_buf(), request.command.clone());
        let mut highlights = lock(&self.inner.highlights);
        let Some(key) = request.key() else {
            // Can't be cached: the tracked reply is for other text, so it's stale.
            highlights.remove(&slot);
            drop(highlights);
            if let Some(client) = self.running(path) {
                drop(client.send(
                    &request.command,
                    request.arguments.clone(),
                    request.kind.clone(),
                ));
            }
            return None;
        };
        if let Some(tracked) = highlights.get_mut(&slot) {
            if tracked.key == key {
                if let Some(stored) = &tracked.reply {
                    return Some(stored.get());
                }
                match tracked.pending.as_ref().and_then(|p| p.try_get()) {
                    None => return None,
                    Some(HelperOutcome::Reply(reply)) => {
                        let stored = Stored::new(reply);
                        let result = stored.get();
                        tracked.reply = Some(stored);
                        tracked.pending = None;
                        return Some(result);
                    }
                    // The helper died before answering: forget it and send again below.
                    Some(HelperOutcome::TimedOut) | Some(HelperOutcome::Failed) => {}
                }
            }
            highlights.remove(&slot);
        }
        // The lock is held across the send so a redraw triggered by a fast reply can't
        // send the same key a second time before it's tracked.
        let client = self.running(path)?;
        let pending = client.send_with_hook(
            &request.command,
            request.arguments.clone(),
            request.kind.clone(),
            Box::new(request_redraw),
        );
        highlights.insert(
            slot,
            Tracked {
                key,
                pending: Some(pending),
                reply: None,
            },
        );
        None
    }
}

impl Drop for HelperPool {
    fn drop(&mut self) {
        self.inner.closed.store(true, Ordering::SeqCst);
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

/// Sets what `request_redraw` does (ask the line editor to redraw).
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
    /// own, started if needed.
    Validation(&'a HelperPool),
    /// Only a session helper that's already running.
    RunningOnly,
    /// Highlighting: a running session helper; if there is none, one is started in the
    /// background and this time the caller gets `None`.
    Highlight,
}

impl HelperAccess<'_> {
    pub fn client(&self, path: &Path) -> Option<Arc<HelperClient>> {
        let session = session_pool();
        match self {
            HelperAccess::Validation(pass) => session
                .and_then(|s| s.running(path))
                .or_else(|| pass.get_or_start(path)),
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
    }

    fn fake(handler: impl Fn(HelperRequest, Responder) + Send + Sync + 'static) -> Fake {
        let handler = Arc::new(handler);
        let starts = Arc::new(AtomicUsize::new(0));
        let (ended_tx, ended) = unbounded();
        let s = starts.clone();
        let pool = HelperPool::with_starter(Box::new(move |_path: &Path| {
            s.fetch_add(1, Ordering::SeqCst);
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
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| assert!(f.pool.get_or_start(Path::new("/other")).is_some()));
            }
        });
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
        f.pool.start_in_background(path());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(f.starts.load(Ordering::SeqCst), 2);
        let warnings = f.warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1, "{:?}", warnings);
        assert!(warnings[0].contains("/fake/helper"), "{}", warnings[0]);
    }

    #[test]
    fn a_start_failure_warns_once() {
        let pool = HelperPool::with_starter(Box::new(|_: &Path| error("no such helper")));
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let w = warnings.clone();
        pool.set_warning_sink(Box::new(move |m| w.lock().unwrap().push(m)));
        assert!(pool.get_or_start(path()).is_none());
        assert!(pool.get_or_start(path()).is_none());
        let warnings = warnings.lock().unwrap();
        assert_eq!(warnings.len(), 1, "{:?}", warnings);
        assert!(warnings[0].contains("no such helper"), "{}", warnings[0]);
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

    #[test]
    fn start_in_background_starts_once() {
        let f = fake(|_, _| {});
        for _ in 0..3 {
            f.pool.start_in_background(path());
        }
        poll(|| f.pool.running(path()));
        f.pool.start_in_background(path());
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(f.starts.load(Ordering::SeqCst), 1);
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
    fn a_reply_for_an_older_key_is_dropped() {
        let (tx, rx) = unbounded::<(String, Responder)>();
        let f = fake(move |req, resp| {
            let _ = tx.send((text_of(&req), resp));
        });
        f.pool.get_or_start(path()).unwrap();
        assert!(f.pool.highlight_lookup(path(), &request("a")).is_none());
        assert!(f.pool.highlight_lookup(path(), &request("b")).is_none());
        let (ta, ra) = rx.recv_timeout(LONG).unwrap();
        let (tb, rb) = rx.recv_timeout(LONG).unwrap();
        assert_eq!((ta.as_str(), tb.as_str()), ("a", "b"));
        ra.reply(Ok(Value::from("a")));
        std::thread::sleep(Duration::from_millis(200));
        assert!(f.pool.highlight_lookup(path(), &request("b")).is_none());
        rb.reply(Ok(Value::from("b")));
        let reply = poll(|| f.pool.highlight_lookup(path(), &request("b")));
        assert_eq!(reply.unwrap().to_string(), "b");
        // "a"'s reply wasn't kept: asking for it again sends it again.
        assert!(f.pool.highlight_lookup(path(), &request("a")).is_none());
        let (again, _) = rx.recv_timeout(LONG).unwrap();
        assert_eq!(again, "a");
    }
}
