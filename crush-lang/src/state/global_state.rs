use crate::lang::ast::lexer::LanguageMode;
use crate::lang::command::Command;
use crate::lang::errors::{CrushError, CrushResult, command_error};
use crate::lang::job::Job;
use crate::lang::parser::Parser;
use crate::lang::pipe::{StreamId, ValueReceiver, black_hole};
use crate::lang::printer::Printer;
use crate::lang::job_control::JobController;
use crate::lang::state::contexts::JobContext;
use crate::lang::state::handles::JobType::Background;
use crate::lang::state::handles::{
    JobControlData, JobData, JobHandle, JobInfo, JobStatus, JobType, notify_pause,
    notify_resume, notify_resume_foreground, notify_terminate,
};
use crate::lang::state::id::JobId;
use crate::lang::state::scope::Scope;
use crate::lang::state::warning::Warning;
use crate::lang::threads::{JobThreads, ThreadStore};
use crate::lang::value::Value;
use crate::util::byte_unit::ByteUnit;
use crate::util::temperature::Temperature;
use crossbeam::channel::{Receiver, Sender, bounded};
use num_format::{Grouping, SystemLocale};
use std::collections::HashMap;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::sync::Arc;
use parking_lot::{Mutex, MutexGuard};

/// The default value for how many warnings GlobalState keeps around for later
/// inspection (e.g. via `$crush.warn.list`) before evicting the oldest -- adjustable at
/// runtime via `$crush.warn.limit.set`.
const DEFAULT_WARNING_LIMIT: usize = 100;

/**
A type representing the shared crush state, such as the printer, the running jobs, the running
threads, etc.
 */
#[derive(Clone)]
pub struct FormatData {
    locale: SystemLocale,
    temperature: Option<Temperature>,
    float_precision: u8,
    temperature_precision: u8,
    percentage_precision: u8,
    byte_unit: ByteUnit,
}

#[derive(Clone, Copy)]
pub enum RunMode {
    Interactive,
    NonInteractive,
}

fn country(locale: &str) -> Option<&str> {
    let dot_split = locale.splitn(2, '.').collect::<Vec<_>>();
    let under_split = dot_split[0].splitn(2, '_').collect::<Vec<_>>();
    if under_split.len() == 2 {
        Some(under_split[1])
    } else {
        None
    }
}

impl FormatData {
    pub fn grouping(&self) -> Grouping {
        self.locale.grouping()
    }

    pub fn locale(&self) -> &SystemLocale {
        &self.locale
    }

    pub fn byte_unit(&self) -> ByteUnit {
        self.byte_unit
    }

    pub fn temperature(&self) -> Temperature {
        self.temperature.unwrap_or_else(|| {
            match country(self.locale.name()) {
                // Countries that use Fahrenheit
                Some("US") | Some("BS") | Some("PW") | Some("BZ") | Some("KY") | Some("FM")
                | Some("MH") => Temperature::Fahrenheit,
                // All other countries use Celsius
                Some(_) => Temperature::Celsius,
                // You didn't bother setting a locale, YOU GET KELVIN AS PUNISHMENT
                None => Temperature::Kelvin,
            }
        })
    }

    pub fn float_precision(&self) -> usize {
        self.float_precision as usize
    }
    pub fn percentage_precision(&self) -> usize {
        self.percentage_precision as usize
    }
    pub fn temperature_precision(&self) -> usize {
        self.temperature_precision as usize
    }
}

#[derive(Clone)]
pub struct GlobalState {
    data: Arc<Mutex<StateData>>,
    threads: ThreadStore,
    printer: Printer,
    parser: Parser,
    editor: Arc<Mutex<Option<Box<dyn std::any::Any + Send>>>>,
    /// Listeners registered via `register_stream_listener`, notified (and
    /// removed) via `notify_stream_done` -- see those methods' own doc comments
    /// and `StreamId`'s.
    stream_listeners: Arc<Mutex<HashMap<StreamId, Vec<Sender<()>>>>>,
    /// The process's one real root scope, set once at construction time (see
    /// `main.rs`, which creates it before `GlobalState` itself and hands it
    /// straight in) -- a stable reference anything can reach for when it needs
    /// *a* scope able to resolve global, read-only, intrinsic-to-the-binary
    /// namespace paths (e.g. deserializing a `Command` value sent over pup's
    /// wire protocol -- see `crush-lang/src/command/closure.rs`'s own comment
    /// on exactly this, and `src/builtins/users.rs`'s `r#do`, the first real
    /// caller), without needing (and so without incidentally keeping alive)
    /// whatever local scope happened to be calling at the time. Deliberately
    /// *not* `root_scope.clone()`'s only valid use here -- see that doc comment
    /// for the reference-cycle bug this specifically exists to let callers
    /// avoid.
    root_scope: Scope,
}

/// A job started in the background: `Job::eval()` registers one of these instead of
/// waiting on the pipeline's actual last stage, so `fg` can retrieve its eventual
/// result later.
struct BackgroundJob {
    job_id: JobId,
    value: ValueReceiver,
}

struct StateData {
    format_data: FormatData,
    prompt: Option<Command>,
    title: Option<Command>,
    jobs: Vec<JobData>,
    exit_status: Option<i32>,
    language_mode: LanguageMode,
    run_mode: RunMode,
    warnings: VecDeque<Warning>,
    warning_limit: usize,
    warn_print: bool,
    background_jobs: Vec<BackgroundJob>,
}

impl GlobalState {
    pub fn new(printer: Printer, run_mode: RunMode, root_scope: Scope) -> CrushResult<GlobalState> {
        let locale = SystemLocale::default().or_else(|_| SystemLocale::from_name("C"))?;
        Ok(GlobalState {
            data: Arc::from(Mutex::new(StateData {
                format_data: FormatData {
                    locale,
                    temperature: None,
                    float_precision: 4,
                    temperature_precision: 1,
                    percentage_precision: 2,
                    byte_unit: ByteUnit::Binary,
                },
                exit_status: None,
                prompt: None,
                title: None,
                jobs: Vec::new(),
                language_mode: LanguageMode::Command,
                run_mode,
                warnings: VecDeque::new(),
                warning_limit: DEFAULT_WARNING_LIMIT,
                warn_print: true,
                background_jobs: Vec::new(),
            })),
            threads: ThreadStore::new(),
            printer,
            parser: Parser::new(),
            editor: Arc::from(Mutex::new(None)),
            stream_listeners: Arc::from(Mutex::new(HashMap::new())),
            root_scope,
        })
    }

    /// See the `root_scope` field's own doc comment for what this is for and why a
    /// caller would reach for it instead of whatever scope it already has in hand.
    pub fn root_scope(&self) -> &Scope {
        &self.root_scope
    }

    /// Registers interest in knowing when the table stream identified by `id`
    /// (see `TableInputStream::id`/`StreamId`) has been fully consumed --
    /// called *before* handing that stream off to whatever will actually drain
    /// it (e.g. `Job::eval`, before sending a stream value on to the
    /// pretty-printer), so a consumer that drains and notifies quickly can never
    /// race ahead of this registration existing to receive it. Returns the
    /// receiving half of a fresh one-shot channel; `notify_stream_done` sends on
    /// it (and every other listener registered for the same id) exactly once.
    pub fn register_stream_listener(&self, id: StreamId) -> Receiver<()> {
        let (tx, rx) = bounded(1);
        self.stream_listeners
            .lock()
            .entry(id)
            .or_insert_with(Vec::new)
            .push(tx);
        rx
    }

    /// Notifies every listener registered for `id` (see
    /// `register_stream_listener`) that this stream has now been fully
    /// consumed, then clears the registration -- called by whoever actually
    /// drained it (`PrettyPrinter::print_table_stream`) once it reaches that
    /// stream's own end. A stream nobody ever registered interest in -- the
    /// common case, since most streams are never a bare top-level statement's
    /// own result -- is a harmless no-op lookup.
    pub fn notify_stream_done(&self, id: StreamId) {
        if let Some(listeners) = self.stream_listeners.lock().remove(&id) {
            for listener in listeners {
                let _ = listener.send(());
            }
        }
    }

    pub fn create_job_handle(&self, job_type: JobType) -> JobHandle {
        self.create_job_handle_with_parent(job_type, None, false)
    }

    /// Like `create_job_handle`, but records `parent` as the job this new job is nested
    /// inside (e.g. a closure/block body being evaluated as part of `parent`). Used so
    /// job-related checks can recognize an ancestor job as not being a genuinely separate,
    /// unrelated one.
    ///
    /// `parent_backgrounded` must be `parent`'s own *current* `backgrounded` value, read
    /// by the caller while it still held a live handle to `parent` (see
    /// `EvalContext::parent`'s own doc comment) -- NOT re-derived here from a lookup
    /// into the global job table keyed by the bare id, which can already find nothing
    /// if `parent` finished and got pruned in the moment between the caller reading it
    /// and this call actually running.
    pub fn create_nested_job_handle(
        &self,
        job_type: JobType,
        parent: JobId,
        parent_backgrounded: bool,
    ) -> JobHandle {
        self.create_job_handle_with_parent(job_type, Some(parent), parent_backgrounded)
    }

    fn create_job_handle_with_parent(
        &self,
        job_type: JobType,
        parent: Option<JobId>,
        backgrounded: bool,
    ) -> JobHandle {
        // A finished thread's `ThreadData` entry (see `ThreadStore::spawn`) embeds a
        // `CommandHandle`, and so a `JobHandle` clone, that's only ever dropped by an
        // explicit `reap()`/`join_one()` call -- never automatically just because the
        // underlying OS thread has already returned. The interactive REPL calls `reap()`
        // after every line for exactly this reason; without an equivalent call here,
        // `remove_finished_jobs` below would find that job's `strong_count()` still
        // nonzero (kept alive by that lingering clone) and never reap it, regardless of
        // whether the job was `terminate`d or simply finished on its own -- the
        // job would sit in `jobs` forever even though its underlying process/work
        // is long gone. Must run before acquiring `self.data`'s lock below: it only
        // touches `ThreadStore`'s own separate lock, and needs to actually drop those
        // clones first for `remove_finished_jobs`'s `strong_count()` check to see it.
        self.threads().reap(self.printer());

        let mut data = self.data.lock();
        remove_finished_jobs(&mut data);
        let id = next_id(&data);
        let job = JobHandle::new(id);
        let jd = JobData {
            id,
            job_type,
            parent,
            job_control_data: job.weak_ref(),
            terminated_snapshot: None,
            terminated_snapshot_age: 0,
            terminated_reported: false,
            backgrounded,
        };
        data.jobs.push(jd);
        job
    }

    pub fn current_job(&self) -> Option<JobHandle> {
        let data = self.data.lock();
        for jd in data.jobs.iter().rev() {
            if jd.job_type == Background {
                continue;
            }
            match jd.job_control_data.upgrade() {
                Some(arc) => return Some(JobHandle::from(jd.id, arc)),
                None => {}
            }
        }
        None
    }

    pub fn parser(&self) -> &Parser {
        &self.parser
    }

    pub fn threads(&self) -> &ThreadStore {
        &self.threads
    }

    /// Waits for a job's captured output value without first waiting for every thread
    /// it spawned (a 5-stage pipeline can have up to 5, all sharing `job_id` -- see
    /// `ThreadStore::join_job`) to fully exit -- the job's own last stage still needs to
    /// actually finish producing that value, but nothing here needs the whole job to
    /// have finished *everything* by then. A job that streams its result (e.g. any
    /// table-producing command) keeps sending rows into that stream's own bounded row
    /// channel (see `streams()` in `crate::lang::pipe`) after handing back the stream
    /// handle itself; joining first -- waiting for every stage to fully exit -- before
    /// ever reading that handle would mean nobody drains that channel until the join
    /// returns, so once the row count exceeds the channel's capacity the producer blocks
    /// forever waiting for a reader that can only ever be unblocked by the join it's
    /// blocking. This mirrors how an explicitly backgrounded job (`job &`) already
    /// behaves: `fg` on it also only `recv()`s the job's output, never joins its thread.
    ///
    /// A stream can still fail *after* successfully handing back its handle -- e.g.
    /// `uniq` sends its output stream immediately, then only discovers a non-hashable
    /// value once it actually reads a row -- so a returned `Value::TableInputStream` is
    /// tagged with `job_id`; `TableInputStream::recv()` joins it once the stream is
    /// actually drained to the end, surfacing that failure as a real trailing error
    /// instead of silently treating early termination as clean end-of-stream.
    ///
    /// Every thread under `job_id` is joined immediately, without deferring to that
    /// later drain, if `recv()` itself fails (meaning the job's last stage exited
    /// without ever producing a value at all -- by then every one of them has already
    /// exited, that's *why* the channel disconnected, so the join is immediate) or if
    /// the value received is a plain, non-stream one *and* `job_id` isn't a background
    /// job. A job's output travels over a channel bounded to exactly one value (`pipe()`
    /// in `crate::lang::pipe`), and a job sends its one top-level value exactly once --
    /// so once a plain value has been received, the thread that sent *that value* is
    /// provably done with every channel it could ever block on; all that's left of it is
    /// bounded, CPU-only teardown (return through its call frames, unregister). Blocking
    /// on `join_job` here cannot deadlock and resolves in microseconds regardless of
    /// system load, and doing so (rather than the non-blocking check used to use)
    /// matters: something checking "is any other job still live" right after this call
    /// (e.g. `exit`'s refusal to exit with jobs running) needs a real answer, not a
    /// best-effort one that can still say "yes" for a thread that has, in every way that
    /// matters, already finished.
    ///
    /// The background-job check is essential, not an edge case: `Job::eval`'s
    /// `is_background` branch (`job &`) sends back a plain job-id value the moment it has
    /// registered the *real* pipeline with `add_background_job` -- but that real
    /// pipeline's own stages keep running, deliberately unjoined, under this exact same
    /// `job_id`, for as long as it takes (a `$fs.watch` producer can run forever). Blindly
    /// `join_job`-ing on receipt of that job-id value would defeat the entire point of
    /// `&`, blocking here until the backgrounded work finishes instead of returning
    /// immediately. `job_id`'s presence in `is_background_job` is race-free to check:
    /// `add_background_job` always runs, in the same thread, strictly before the value
    /// announcing it is sent, so by the time it's been received here the registration is
    /// already visible. A *streaming* result is the other case that keeps this
    /// non-blocking, since its producer can legitimately still be doing real, unbounded
    /// work (e.g. `files / --recursive` still walking a large tree) well after handing back
    /// its stream handle -- exactly the case where a caller like `exit` must keep
    /// seeing it as live for as long as that's true, same as a background job.
    ///
    /// Either way, joining also recovers the job's real error instead of the generic
    /// channel-disconnection one `recv()` alone would otherwise surface.
    ///
    /// `handles` is `job`'s own still-outstanding `ThreadHandle`s, as returned by
    /// whatever `Job::eval` call produced `last_input` (see that function's own doc
    /// comment). For the two streaming branches below, they're moved into the
    /// returned value's own producer tag, protecting this job's threads from
    /// `ThreadStore::reap`'s unscoped sweep for as long as the stream itself lives --
    /// not just until this function returns. The other two branches already fully
    /// resolve the job's result inside this call (`try_join_job`/`join_job`, both
    /// still in scope while `handles` is), so `handles` is simply left to drop at the
    /// end of this function for them -- see `ThreadHandle`'s own doc comment for why
    /// that's enough either way.
    pub fn recv_job_result(
        &self,
        job: &JobHandle,
        last_input: &ValueReceiver,
        handles: JobThreads,
    ) -> CrushResult<Value> {
        match last_input.recv() {
            Ok(Value::TableInputStream(stream)) => {
                self.threads().try_join_job(job.id())?;
                stream.with_producer_job(job.clone(), self.threads().clone(), handles);
                Ok(Value::TableInputStream(stream))
            }
            Ok(Value::BinaryInputStream(mut reader)) => {
                self.threads().try_join_job(job.id())?;
                reader.set_producer_job(job.clone(), self.threads().clone(), handles);
                Ok(Value::BinaryInputStream(reader))
            }
            Ok(v) => {
                if self.is_background_job(job.id()) {
                    self.threads().try_join_job(job.id())?;
                } else {
                    self.threads().join_job(job.id())?;
                }
                Ok(v)
            }
            Err(recv_err) => {
                self.threads().join_job(job.id())?;
                Err(recv_err)
            }
        }
    }

    /// Evaluate `job_definition` as one statement of a sequence where only the final
    /// statement's value matters -- used by `execute::source` for a sourced script's
    /// own top-level statements, the same "last statement, or discard" idea
    /// `Closure::eval_inner` and `ValueDefinition::JobListDefinition::eval` already
    /// implement for a closure body and a `$(a; b; c)` job list respectively (each
    /// keeps its own copy rather than calling this: a closure also has to handle a
    /// bare `return` landing on *any* statement, not just the last, which needs a real
    /// pipe on every statement, not just this one; see `Closure::eval_inner`'s own
    /// comments).
    ///
    /// Every statement but `last` gets `black_hole()` as its own output in place of
    /// whatever `job_context.output` already was: `Job::eval` already joins and
    /// discards a non-pipeline output's job synchronously, all on its own (see that
    /// function's own doc comment for why), so there's nothing further to do here for
    /// those. `last` keeps `job_context.output` exactly as the caller set it --
    /// preserving its real `is_pipeline()`-ness, which some commands (e.g. `cmd`,
    /// deciding whether to inherit the real terminal or capture its child's output as
    /// a stream) branch on -- so its value, if any, reaches the real destination
    /// exactly like it always did; any threads still outstanding for it are joined
    /// explicitly right here, since `execute::source` has no way to defer them any
    /// further up the call stack itself.
    pub fn eval_statement(
        &self,
        job_definition: &Job,
        mut job_context: JobContext,
        last: bool,
    ) -> CrushResult<()> {
        if !last {
            job_context.output = black_hole();
        }
        let handles = job_definition.eval(job_context)?;
        for handle in handles {
            if let Err(e) = self.threads().join_one(handle.id()) {
                if !e.is_send_disconnected() {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    pub fn printer(&self) -> &Printer {
        &self.printer
    }

    pub fn format_data(&self) -> FormatData {
        self.data.lock().format_data.clone()
    }

    pub fn set_exit_status(&self, status: i32) {
        let mut data = self.data.lock();
        data.exit_status = Some(status);
    }

    pub fn exit_status(&self) -> Option<i32> {
        let data = self.data.lock();
        data.exit_status
    }

    pub fn set_language_mode(&self, mode: LanguageMode) {
        let mut data = self.data.lock();
        data.language_mode = mode;
    }

    pub fn language_mode(&self) -> LanguageMode {
        let data = self.data.lock();
        data.language_mode
    }

    pub fn run_mode(&self) -> RunMode {
        let data = self.data.lock();
        data.run_mode
    }

    /// Report a non-fatal, partial failure. Stores it in the bounded warning log
    /// (evicting the oldest entry past the current warning_limit) and, in interactive
    /// mode, also prints it immediately via the printer -- unless printing has been
    /// disabled via `set_warn_print`.
    pub fn warn(&self, err: &CrushError) {
        self.report_warning(Warning::from_error(err));
    }

    /// `warn`, for an already-built `Warning` rather than a `CrushError` to derive one
    /// from -- e.g. a `Log` frame received from a native command, which carries its
    /// own log level and is attributed to the invoking call site rather than to any
    /// error (see `serialization::ResponseContext`).
    pub fn report_warning(&self, warning: Warning) {
        let (run_mode, warn_print) = {
            let mut data = self.data.lock();
            data.warnings.push_back(warning.clone());
            while data.warnings.len() > data.warning_limit {
                data.warnings.pop_front();
            }
            (data.run_mode, data.warn_print)
        };
        if let RunMode::Interactive = run_mode {
            if warn_print {
                self.printer.warning(warning);
            }
        }
    }

    /// Like `warn` -- records `err` in the bounded warning log `$crush.warn.list` reads --
    /// but always prints it too, exactly once, whatever the run mode or `warn_print`
    /// setting: for a problem the user has to be told about even when running a script,
    /// such as a module that failed to load (see `crate::lang::modules`).
    pub fn warn_always(&self, err: &CrushError) {
        let warning = Warning::from_error(err);
        {
            let mut data = self.data.lock();
            data.warnings.push_back(warning.clone());
            while data.warnings.len() > data.warning_limit {
                data.warnings.pop_front();
            }
        }
        self.printer.warning(warning);
    }

    /// The current contents of the bounded warning log, oldest first.
    pub fn warnings(&self) -> Vec<Warning> {
        let data = self.data.lock();
        data.warnings.iter().cloned().collect()
    }

    /// How many warnings are kept before the oldest gets evicted.
    pub fn warning_limit(&self) -> usize {
        let data = self.data.lock();
        data.warning_limit
    }

    /// Whether a warning is also printed immediately (in interactive mode) as soon as
    /// it's reported, rather than only being visible later via `$crush.warn.list`.
    pub fn warn_print(&self) -> bool {
        let data = self.data.lock();
        data.warn_print
    }

    /// Change whether a warning is also printed immediately (in interactive mode) as
    /// soon as it's reported.
    pub fn set_warn_print(&self, value: bool) {
        let mut data = self.data.lock();
        data.warn_print = value;
    }

    /// Change how many warnings are kept before the oldest gets evicted. If the log
    /// already holds more than the new limit, it's trimmed immediately rather than
    /// waiting for the next warning to catch up.
    pub fn set_warning_limit(&self, limit: usize) {
        let mut data = self.data.lock();
        data.warning_limit = limit;
        while data.warnings.len() > data.warning_limit {
            data.warnings.pop_front();
        }
    }

    pub fn set_locale(&self, new_locale: SystemLocale) {
        let mut data = self.data.lock();
        data.format_data.locale = new_locale;
    }

    pub fn set_prompt(&self, prompt: Option<Command>) {
        let mut data = self.data.lock();
        data.prompt = prompt;
    }

    pub fn prompt(&self) -> Option<Command> {
        let data = self.data.lock();
        data.prompt.as_ref().map(|a| a.clone())
    }

    pub fn title(&self) -> Option<Command> {
        let data = self.data.lock();
        data.title.as_ref().map(|a| a.clone())
    }

    pub fn set_title(&self, prompt: Option<Command>) {
        let mut data = self.data.lock();
        data.title = prompt;
    }

    /// The plain list of currently *live* jobs -- never includes a merely-remembered
    /// `terminated_snapshot` row (see that field's doc comment, and
    /// `jobs_for_listing` just below). Every internal caller that needs to know whether
    /// work is still genuinely running -- `exit`'s own "are there other jobs" check,
    /// `timeout`'s grace-period polling loop, anything else under `src/builtins` -- must
    /// keep using this one, not `jobs_for_listing`. Confirmed directly: handing a
    /// snapshot row to `exit`'s check made `exit` wrongly refuse ("There are running
    /// jobs.") long after a terminated job's process was actually gone, and handing one
    /// to `timeout`'s polling loop made it treat an already-dead job as still alive.
    pub fn jobs(&self) -> Vec<JobInfo> {
        let data = self.data.lock();
        let mut res = Vec::new();
        for jd in data.jobs.iter() {
            if let Some(arc) = jd.job_control_data.upgrade() {
                let live_job = arc.lock();
                res.push(JobInfo {
                    id: jd.id,
                    job_type: jd.job_type,
                    definition: live_job.definition.text().to_string(),
                    status: live_job.status(),
                    parent: jd.parent,
                });
            }
        }
        res
    }

    /// Like `jobs`, but used *only* by the `jobs` builtin command itself (see
    /// `src/builtins/control/mod.rs`): additionally reports a job that was just
    /// terminated -- via `terminate`, or a signal death noticed by `cmd.rs`'s
    /// `spawn_child_wait` -- one last time, falling back to its `terminated_snapshot`
    /// once its live data is already gone (see that field's doc comment for why a
    /// fallback is needed at all: an external job's underlying thread can finish, and
    /// so get reaped, within microseconds of being killed -- long before *any*
    /// subsequent `jobs` listing, which always reaps already-finished jobs first, could
    /// otherwise have seen it).
    ///
    /// A specific *termination event* is reported at most once -- not "this job is
    /// hidden forever once it's ever been Terminated": `JobData::terminated_reported`
    /// is set the very first time this method reports a `Terminated` status for a
    /// given job, via *either* path (the one-time `terminated_snapshot` fallback, or
    /// live data that happens to already read `Terminated`), and a later call skips
    /// that job *only while* it's still observably `Terminated` -- either still alive
    /// with that same live status, or already fully gone (no live data and no
    /// snapshot, i.e. it finished dying in between and there's nothing further to
    /// report). If its live status has since moved away from `Terminated` (e.g.
    /// `resume` on an internal job that was marked `Terminated` but never actually
    /// stopped -- see `tests/resume_after_terminate_shows_current_status.crush`), it is
    /// reported again under its *current* status, and `terminated_reported` is cleared
    /// so a later, genuinely new termination gets its own one-time report too (on top
    /// of the same clearing `snapshot` already does for an explicit fresh `terminate`
    /// call).
    ///
    /// The one-time-report mechanism (regardless of the above) exists to close two
    /// races a narrower "only guard against re-snapshotting" fix does not: confirmed
    /// directly that even with `mark_terminated_and_snapshot`'s own re-snapshot guard
    /// in place (necessary, but insufficient alone), two back-to-back listings right
    /// after `terminate`, with no settle delay, still intermittently both reported the
    /// job `Terminated` -- not because of a second snapshot, but because its live data
    /// can still legitimately read `Terminated` for a little while after the snapshot
    /// from the first listing was already consumed (the underlying thread hasn't
    /// finished exiting and being reaped yet). The same flag also closes the separate
    /// "a job that never actually stops after being marked `Terminated`" case (an
    /// internal job -- a closure/loop -- that never checks its own control channel):
    /// its live status would otherwise keep reading `Terminated` and being reported
    /// indefinitely, for as long as that job's thread keeps running, which
    /// contradicted "reported once" just as much -- *unless* it's since been
    /// `resume`d, in which case it should show up again as `Running`/`Paused`, not
    /// stay hidden just because it was once `Terminated`.
    pub fn jobs_for_listing(&self) -> Vec<JobInfo> {
        let mut data = self.data.lock();
        let mut res = Vec::new();
        let mut just_reported_terminated = Vec::new();
        let mut no_longer_terminated = Vec::new();
        for jd in data.jobs.iter() {
            let live = jd
                .job_control_data
                .upgrade()
                .map(|arc| {
                    let live_job = arc.lock();
                    (live_job.status(), live_job.definition.text().to_string())
                });

            if jd.terminated_reported {
                match &live {
                    // Fully gone, with nothing left to report -- stays hidden.
                    None => continue,
                    // Still the same termination this job was already reported for --
                    // stays hidden.
                    Some((status, _)) if *status == JobStatus::Terminated => continue,
                    // Resumed (or otherwise no longer Terminated) since its one-time
                    // report -- fall through and report its current status instead,
                    // and stop suppressing this job going forward.
                    Some(_) => no_longer_terminated.push(jd.id),
                }
            }

            if let Some(definition) = &jd.terminated_snapshot {
                res.push(JobInfo {
                    id: jd.id,
                    job_type: jd.job_type,
                    definition: definition.clone(),
                    status: JobStatus::Terminated,
                    parent: jd.parent,
                });
                just_reported_terminated.push(jd.id);
                continue;
            }

            if let Some((status, definition)) = live {
                res.push(JobInfo {
                    id: jd.id,
                    job_type: jd.job_type,
                    definition,
                    status,
                    parent: jd.parent,
                });
                if status == JobStatus::Terminated {
                    just_reported_terminated.push(jd.id);
                }
            }
        }
        for id in just_reported_terminated {
            if let Some(jd) = data.jobs.iter_mut().find(|jd| jd.id == id) {
                jd.terminated_snapshot = None;
                jd.terminated_reported = true;
            }
        }
        for id in no_longer_terminated {
            if let Some(jd) = data.jobs.iter_mut().find(|jd| jd.id == id) {
                jd.terminated_reported = false;
            }
        }
        res
    }

    /// Whether termination has been requested for `job` *or any job it is nested
    /// inside*. A closure body runs as its own nested job (see `descendant_job_ids`),
    /// and `terminate` only reaches descendants that already exist at the moment it
    /// runs -- a nested job created *after* its ancestor was terminated (e.g. a
    /// backgrounded `{while {$true} {}} &` terminated before its worker thread got as
    /// far as creating the block body's nested job) never has its own flag set at all.
    /// Walking up the ancestry here closes that gap for a caller that polls (`while`/
    /// `loop`, once per iteration). Lock order matches `terminate`'s own: `self.data`
    /// first, then each job's own lock.
    pub fn termination_requested_including_ancestors(&self, job: &JobHandle) -> bool {
        if job.termination_requested() {
            return true;
        }
        let data = self.data.lock();
        let mut next = data
            .jobs
            .iter()
            .find(|jd| jd.id == job.id())
            .and_then(|jd| jd.parent);
        let mut visited = HashSet::new();
        while let Some(parent_id) = next {
            if !visited.insert(parent_id) {
                break;
            }
            let Some(jd) = data.jobs.iter().find(|jd| jd.id == parent_id) else {
                break;
            };
            if let Some(live) = jd.job_control_data.upgrade() {
                if JobHandle::from(jd.id, live).termination_requested() {
                    return true;
                }
            }
            next = jd.parent;
        }
        false
    }

    /// Terminates `jid`, and every job nested inside it (see `descendant_job_ids`'s doc
    /// comment) -- so terminating a job that's currently running a closure (e.g. one of
    /// `$stream.tee`'s branches) also reaches whatever that closure's own body is doing,
    /// not just `jid`'s own directly-registered controllers.
    ///
    /// Only `jid` itself gets a `terminated_snapshot` (see that field's doc comment), and
    /// only if it isn't holding the foreground (see `terminate_and_snapshot`) --
    /// descendants are terminated exactly as before this existed (status flip + control
    /// broadcast only). Otherwise a single `terminate` on a job with several nested
    /// closure jobs underneath it would leave one phantom "Terminated" row per
    /// descendant for `jobs` to report, instead of just the one row the user actually
    /// asked about.
    pub fn terminate(&self, jid: JobId) -> CrushResult<()> {
        let mut to_notify: Vec<JobController> = Vec::new();
        let res = {
            let mut data = self.data.lock();
            let res = terminate_and_snapshot(&mut data, jid);
            if let Ok(controllers) = &res {
                to_notify.extend(controllers.iter().cloned());
            }
            for id in descendant_job_ids(&data, jid) {
                if let Ok(job) = get_job(&mut data, id, false) {
                    let mut guard = job.lock();
                    if let Ok(controllers) = guard.terminate() {
                        to_notify.extend(controllers);
                    }
                }
            }
            res.map(|_| ())
        };
        // Notified only after every lock above (this job's, every descendant's, and
        // `data` itself) is dropped -- see `JobController`'s own doc comment for why: a
        // controller's `terminate()` can block (e.g. a bounded channel nobody is
        // draining yet), and calling it while still holding any of those locks would
        // stop every other, unrelated caller needing the same lock dead until the block
        // resolves, which can be forever.
        notify_terminate(&to_notify);
        res
    }

    /// Notes that `jid`'s underlying external process was observed to have died from a
    /// real OS signal sent directly to it (e.g. via `$host.signal`), entirely bypassing
    /// crush's own job-control plumbing -- called from `cmd.rs`'s `spawn_child_wait`.
    /// Bookkeeping only (see `JobControlData::mark_terminated`): deliberately does
    /// *not* notify this job's registered controllers the way `terminate` does, since
    /// the process is already dead and nothing needs telling -- broadcasting a real
    /// `StreamControlMessage::Terminate` here would instead make `cmd`'s own
    /// `wait_for_child_inner` treat this as an explicit termination request and return
    /// an error, aborting the enclosing script even for an entirely ordinary
    /// signal-caused death (a pipeline stage killed by `SIGPIPE`, say). Takes the same
    /// `terminated_snapshot` as `terminate` so `jobs` can still report it once, for the
    /// same reason.
    pub fn mark_terminated_by_signal(&self, jid: JobId) {
        let mut data = self.data.lock();
        let _ = mark_terminated_and_snapshot(&mut data, jid);
    }

    /// Like `terminate`, but pauses `jid` and every job nested inside it.
    ///
    /// A paused job no longer holds the foreground (the prompt comes back; only `fg`
    /// gives it the foreground again -- `bg`/`resume` resume it in place), so this is
    /// also the one place every pause -- Ctrl-Z, the `pause` builtin, a kernel-imposed
    /// stop of an external command (`cmd.rs`'s `Stopped` arm) -- marks the job and its
    /// descendants `backgrounded` (see `JobData::backgrounded`).
    pub fn pause(&self, jid: JobId) -> CrushResult<()> {
        let mut to_notify: Vec<JobController> = Vec::new();
        let res = {
            let mut data = self.data.lock();
            let arc = get_job(&mut data, jid, true)?;
            // Before any controller hears about the pause, so nothing woken by it (e.g.
            // `Job::eval`'s pause branch) can observe the job as still foreground.
            set_backgrounded(&mut data, jid, true);
            let res = arc.lock().pause();
            if let Ok(controllers) = &res {
                to_notify.extend(controllers.iter().cloned());
            }
            for id in descendant_job_ids(&data, jid) {
                if let Ok(job) = get_job(&mut data, id, false) {
                    let mut guard = job.lock();
                    if let Ok(controllers) = guard.pause() {
                        to_notify.extend(controllers);
                    }
                }
            }
            res.map(|_| ())
        };
        // See `GlobalState::terminate`'s own comment for why this happens only after
        // every lock above is dropped.
        notify_pause(&to_notify);
        res
    }

    /// Like `terminate`, but resumes `jid` and every job nested inside it.
    pub fn resume(&self, jid: JobId) -> CrushResult<()> {
        let mut to_notify: Vec<JobController> = Vec::new();
        let res = {
            let mut data = self.data.lock();
            let res = get_job(&mut data, jid, true)?.lock().resume();
            if let Ok(controllers) = &res {
                to_notify.extend(controllers.iter().cloned());
            }
            for id in descendant_job_ids(&data, jid) {
                if let Ok(job) = get_job(&mut data, id, false) {
                    let mut guard = job.lock();
                    if let Ok(controllers) = guard.resume() {
                        to_notify.extend(controllers);
                    }
                }
            }
            res.map(|_| ())
        };
        // See `GlobalState::terminate`'s own comment for why this happens only after
        // every lock above is dropped.
        notify_resume(&to_notify);
        res
    }

    /// Like `resume`, but for `fg` specifically -- see `JobControl::resume_foreground`
    /// for what that changes and why `bg`/`resume` must keep using plain
    /// `resume` instead.
    pub fn resume_foreground(&self, jid: JobId) -> CrushResult<()> {
        let mut to_notify: Vec<JobController> = Vec::new();
        let res = {
            let mut data = self.data.lock();
            let res = get_job(&mut data, jid, true)?.lock().resume_foreground();
            if let Ok(controllers) = &res {
                to_notify.extend(controllers.iter().cloned());
            }
            for id in descendant_job_ids(&data, jid) {
                if let Ok(job) = get_job(&mut data, id, false) {
                    let mut guard = job.lock();
                    if let Ok(controllers) = guard.resume_foreground() {
                        to_notify.extend(controllers);
                    }
                }
            }
            res.map(|_| ())
        };
        // See `GlobalState::terminate`'s own comment for why this happens only after
        // every lock above is dropped.
        notify_resume_foreground(&to_notify);
        res
    }

    /// The live `JobHandle` for `jid`, if it still exists -- lets a caller that already
    /// knows a job's id (rather than discovering it via `current_job()`) register its
    /// own controller directly against that job, the same way `Job::eval` registers one
    /// against its own job to notice a pause. `fg` uses this: once it hands a
    /// background job's id to `resume()` and starts waiting on its result, a second
    /// pause of that same job (e.g. another Ctrl-Z; see `get_job`'s `fg` parameter,
    /// which is what makes `current_job()` keep finding this job rather than `fg`'s own
    /// wrapper job once `resume()` has touched it) needs to reach `fg`'s own wait, not
    /// just the external process -- otherwise `fg` would keep blocking on a value the
    /// job's worker thread won't produce again until resumed a second time, exactly the
    /// same class of "interactive session can't get back to the prompt" bug `Job::eval`
    /// itself was fixed for.
    pub fn job_handle(&self, jid: JobId) -> CrushResult<JobHandle> {
        let mut data = self.data.lock();
        let arc = get_job(&mut data, jid, false)?;
        Ok(JobHandle::from(jid, arc))
    }

    /// Register a job whose eventual result should be retrievable later via `fg` --
    /// started with a trailing `&`, or paused (e.g. Ctrl-Z) while `Job::eval` or `fg`
    /// was waiting on it: `value` is the receiver for whatever the pipeline's actual last
    /// stage eventually sends.
    ///
    /// Deliberately *not* where a job's foreground status changes (see
    /// `JobData::backgrounded`): by the time any caller registers a job here, it has
    /// already been marked -- by `Job::eval`'s trailing-`&` check, or by `pause` -- and
    /// a paused job nested inside a foreground one is never registered here at all.
    pub fn add_background_job(&self, job_id: JobId, value: ValueReceiver) {
        let mut data = self.data.lock();
        data.background_jobs.push(BackgroundJob { job_id, value });
    }

    /// True if `job_id` currently has a pending result registered in the background-job
    /// registry (not yet `fg`'d). This is a question about that *registry* -- "is there
    /// a parked result receiver for this exact id" -- used by `recv_job_result` to decide
    /// whether receiving a plain value means the job's threads are done (see its doc
    /// comment). It is deliberately *not* the answer to "is this job holding the
    /// foreground": a job nested inside a backgrounded one is never itself registered
    /// here. Use `is_backgrounded` for that.
    pub fn is_background_job(&self, job_id: JobId) -> bool {
        let data = self.data.lock();
        data.background_jobs.iter().any(|job| job.job_id == job_id)
    }

    /// True if `job_id` is currently not holding the foreground, directly or via any
    /// job it's nested inside (however many levels deep), however it got there --
    /// trailing `&`, or a pause (Ctrl-Z, `pause`, a kernel stop), possibly followed by
    /// `bg`. See `JobData::backgrounded` for how that's kept current at every
    /// transition, and why it's stored per job rather than computed by walking
    /// `parent` links at query time.
    pub fn is_backgrounded(&self, job_id: JobId) -> bool {
        let data = self.data.lock();
        data.jobs
            .iter()
            .find(|jd| jd.id == job_id)
            .is_some_and(|jd| jd.backgrounded)
    }

    /// Sets `job_id`'s and its live descendants' foreground status (see
    /// `JobData::backgrounded`). Called with `true` by `Job::eval` for a trailing-`&`
    /// job, before any of its stages dispatch, and by `fg` with its own caller's value
    /// when handing a job the foreground back. (`pause` sets it too, internally.)
    pub fn set_backgrounded(&self, job_id: JobId, backgrounded: bool) {
        let mut data = self.data.lock();
        set_backgrounded(&mut data, job_id, backgrounded);
    }

    /// Remove and return the named background job's receiver, if one is registered.
    pub fn take_background_job(&self, job_id: JobId) -> Option<ValueReceiver> {
        let mut data = self.data.lock();
        let mut matching = data
            .background_jobs
            .extract_if(.., |job| job.job_id == job_id)
            .collect::<Vec<_>>();
        matching.pop().map(|job| job.value)
    }

    /// Remove and return the most recently backgrounded job's id and receiver, if any is
    /// registered. Returns the id too (unlike `take_background_job`, where the caller
    /// already has it) because `fg` needs it to `resume()` the job before waiting on it
    /// -- a job registered here because it was paused (e.g. via Ctrl-Z), rather than
    /// started with a trailing `&`, sits suspended until something resumes it.
    pub fn take_last_background_job(&self) -> Option<(JobId, ValueReceiver)> {
        let mut data = self.data.lock();
        data.background_jobs.pop().map(|job| (job.job_id, job.value))
    }

    /// Type-erased so crush-lang itself never has to name `reedline::Reedline`
    /// (and so never needs `reedline` -- or, transitively, `nu-ansi-term`/
    /// `signal-hook` -- as a dependency at all): only `crush-interactive` (the
    /// only crate that ever constructs a real editor) and `$crush.history`
    /// (`src/builtins/crush.rs`, which already depends on `reedline` directly
    /// for other reasons) ever call this, and both downcast back to the
    /// concrete type themselves. A lean consumer of crush-lang -- a
    /// native-command binary chief among them -- never constructs or reads
    /// one, so this field costs it nothing beyond the `Box` itself.
    pub fn set_editor(&self, editor: Option<Box<dyn std::any::Any + Send>>) {
        let mut data = self.editor.lock();
        *data = editor;
    }

    pub fn editor(&self) -> MutexGuard<'_, Option<Box<dyn std::any::Any + Send>>> {
        self.editor.lock()
    }

    pub fn set_byte_unit(&self, b: ByteUnit) {
        self.data.lock().format_data.byte_unit = b;
    }

    pub fn set_float_precision(&self, p: u8) {
        self.data.lock().format_data.float_precision = p;
    }

    pub fn set_percentage_precision(&self, p: u8) {
        self.data.lock().format_data.percentage_precision = p;
    }

    pub fn set_temperature_precision(&self, p: u8) {
        self.data.lock().format_data.temperature_precision = p;
    }
}

fn next_id(data: &MutexGuard<StateData>) -> JobId {
    for new_id in 0usize.. {
        let mut ok = true;
        for jd in &data.jobs {
            if new_id == usize::from(jd.id) {
                ok = false;
                break;
            }
        }
        if ok {
            return JobId::from(new_id);
        }
    }
    unreachable!()
}

fn get_job(
    data: &mut MutexGuard<StateData>,
    target_id: JobId,
    fg: bool,
) -> CrushResult<Arc<Mutex<JobControlData>>> {
    for (idx, jd) in data.jobs.iter().enumerate() {
        if jd.id == target_id {
            match jd.job_control_data.upgrade() {
                None => return command_error(format!("Unknown job `{}`", target_id)),
                Some(arc) => {
                    if fg {
                        let tmp = data.jobs.remove(idx);
                        data.jobs.push(tmp);
                    }
                    return Ok(arc);
                }
            }
        }
    }
    command_error(format!("Unknown job `{}`", target_id))
}

/// Terminates a single job (not its descendants -- see `GlobalState::terminate`, the
/// only caller, for that) and snapshots its definition into its `JobData` entry's
/// `terminated_snapshot` (see that field's doc comment for why) in the same breath,
/// while `job_control_data` (found via `get_job`, just above) is still guaranteed alive.
///
/// The snapshot is only taken for a job not holding the foreground (`JobData::
/// backgrounded`) -- the same gate `cmd.rs`'s `Signaled` arm applies to its own
/// signal-death bookkeeping, for the same reason. A foreground job interrupted by
/// Ctrl-C, or the jobs `timeout`'s sweep terminates under the command it's running,
/// were never put in the background by anyone, so a one-time "Terminated" row for them
/// in `jobs` afterward would be a misleading phantom; they're just reaped silently.
fn terminate_and_snapshot(
    data: &mut MutexGuard<StateData>,
    jid: JobId,
) -> CrushResult<Vec<JobController>> {
    let arc = get_job(data, jid, false)?;
    let (definition, controllers) = {
        let mut guard = arc.lock();
        let definition = guard.definition.text().to_string();
        let controllers = guard.terminate()?;
        (definition, controllers)
    };
    let backgrounded = data
        .jobs
        .iter()
        .find(|jd| jd.id == jid)
        .is_some_and(|jd| jd.backgrounded);
    if backgrounded {
        snapshot(data, jid, definition);
    }
    Ok(controllers)
}

/// Like `terminate_and_snapshot`, but for `GlobalState::mark_terminated_by_signal`:
/// marks the job `Terminated` via `JobControlData::mark_terminated` (bookkeeping only,
/// no controller broadcast -- see that method's doc comment for why) rather than the
/// full `terminate`, and likewise takes a snapshot while `job_control_data` is still
/// guaranteed alive.
///
/// Skips re-snapshotting if the job's status is *already* `Terminated`: for an external
/// `cmd` job, crush's own `terminate` kills the child with a real signal too, so the
/// same death this is reacting to is very often *also* a direct, near-simultaneous
/// side effect of a `terminate_and_snapshot` call that already ran moments ago and
/// already took its own snapshot. Without this guard, this call would take a *second*
/// snapshot regardless of whether the first one had already been reported and consumed
/// by a `jobs` listing in between -- resurrecting it, and making the job show
/// `Terminated` twice instead of once. Confirmed directly: `terminate`, then two
/// back-to-back `jobs | materialize` listings with no settle delay between them, both
/// showed the row as `Terminated` before this guard existed (a third listing, after a
/// delay, finally showed it gone) -- see
/// `tests/terminate_then_double_listing_shows_terminated_once.crush`.
fn mark_terminated_and_snapshot(data: &mut MutexGuard<StateData>, jid: JobId) -> CrushResult<()> {
    let arc = get_job(data, jid, false)?;
    let snapshot_definition = {
        let mut guard = arc.lock();
        let already_terminated = guard.status() == JobStatus::Terminated;
        let definition = guard.definition.text().to_string();
        guard.mark_terminated();
        if already_terminated { None } else { Some(definition) }
    };
    if let Some(definition) = snapshot_definition {
        snapshot(data, jid, definition);
    }
    Ok(())
}

/// Records `definition` as `jid`'s `terminated_snapshot`, resetting its reap-pass age
/// (see `JobData::terminated_snapshot_age`) and its `terminated_reported` flag (see that
/// field's doc comment for why a fresh snapshot re-arms it) back to their initial
/// values -- shared by `terminate_and_snapshot` and `mark_terminated_and_snapshot`.
fn snapshot(data: &mut MutexGuard<StateData>, jid: JobId, definition: String) {
    if let Some(jd) = data.jobs.iter_mut().find(|jd| jd.id == jid) {
        jd.terminated_snapshot = Some(definition);
        jd.terminated_snapshot_age = 0;
        jd.terminated_reported = false;
    }
}

/// Every currently-live job nested (directly or transitively) inside `jid` -- e.g. a
/// closure/block body being evaluated as part of a job somewhere under `jid`, however
/// many levels deep -- found by walking `parent` links (see `JobData::parent` and
/// `create_nested_job_handle`), not including `jid` itself.
///
/// `Job::eval`'s own `is_background`/foreground join logic, `ThreadStore::join_job`, and
/// everything else that tracks a *job's own threads* already works correctly without
/// this: a closure's body shares the thread-tracking `CommandHandle`/`ThreadStore`
/// machinery of whichever job dispatched it, so joining/waiting still sees those
/// threads. What a nested job gets that's genuinely its *own* is a fresh
/// `JobControlData` (`create_nested_job_handle`), which is what `terminate`/
/// `pause`/`resume` (`GlobalState::terminate`/`pause`/`resume`) actually
/// send a message to -- so without this, telling a job to stop would leave anything
/// still running inside a closure it's currently evaluating completely unreachable,
/// e.g. a `$stream.tee` branch's own command never seeing termination even after tee
/// itself does.
///
/// Guards against revisiting an id: `JobId`s are recycled (`next_id` hands out the
/// smallest currently-unused one) the moment a job's own entry is pruned, and a fast
/// enough producer of short-lived nested jobs (e.g. a busy `while` loop dispatching a
/// trivial condition/body closure on every single iteration) can make a *snapshot* of
/// `data.jobs` -- taken once, up front, while this whole function holds the lock, so it
/// can't itself change mid-scan -- contain parent links that trace a cycle purely from
/// id reuse across what were, at different real moments, entirely unrelated jobs (e.g.
/// `0`'s recorded parent is `3`, `3`'s is `1`, `1`'s is `0`). Without a visited set, that
/// cycle sends this into an infinite loop -- confirmed directly: a `while {$true} {}`
/// $stream.tee branch reproduced exactly this shape and hung here.
fn descendant_job_ids(data: &MutexGuard<StateData>, jid: JobId) -> Vec<JobId> {
    let mut visited = HashSet::new();
    visited.insert(jid);
    let mut result = Vec::new();
    let mut frontier = vec![jid];
    while let Some(current) = frontier.pop() {
        for jd in &data.jobs {
            if jd.parent == Some(current) && visited.insert(jd.id) {
                result.push(jd.id);
                frontier.push(jd.id);
            }
        }
    }
    result
}

/// Sets `JobData::backgrounded` on `jid` and every job currently nested inside it (the
/// same `descendant_job_ids` walk `pause`/`resume_foreground` use to reach descendants).
fn set_backgrounded(data: &mut MutexGuard<StateData>, jid: JobId, backgrounded: bool) {
    let mut ids = descendant_job_ids(data, jid);
    ids.push(jid);
    for jd in data.jobs.iter_mut() {
        if ids.contains(&jd.id) {
            jd.backgrounded = backgrounded;
        }
    }
}

/// How many `remove_finished_jobs` passes an unconsumed `terminated_snapshot` survives
/// before being dropped anyway -- see `JobData::terminated_snapshot_age`. `jobs`
/// listings and job creation happen often enough in any normal session that this bounds
/// the leak without ever realistically being hit by a user who checks `jobs` at any
/// point afterward; it only kicks in if a terminated/signal-killed job's snapshot is
/// simply never looked at again.
const MAX_TERMINATED_SNAPSHOT_AGE: u32 = 1000;

/// Reaps dead jobs and orphans anything that pointed at one as its `parent`.
///
/// `JobId`s are recycled (`next_id` hands out the smallest currently-unused one) the
/// moment a job's entry is pruned here, so a `parent` left pointing at a dead job's id
/// isn't just stale, it's actively misleading: that id can be handed to a brand new,
/// completely unrelated job, and `descendant_job_ids` would then treat the old,
/// long-lived job as a descendant of it -- e.g. `pause`ing the new job would also
/// silently pause the old, unrelated one. Clearing `parent` to `None` on every surviving
/// job whose parent just died closes that hole without touching id allocation itself
/// (small, consecutive, predictable job ids are a deliberate, kept feature).
fn remove_finished_jobs(data: &mut MutexGuard<StateData>) {
    // Filtered in place, and the dead ids kept inline: this runs every time a job
    // handle is created, and rebuilding the job list and a `HashSet` allocated twice
    // per job even when nothing had died.
    let mut dead_ids: smolset::SmolSet<[JobId; 8]> = smolset::SmolSet::new();
    data.jobs.retain_mut(|jd| {
        match jd.job_control_data.strong_count() {
            // A dead job that still carries an unconsumed `terminated_snapshot` (see that
            // field's doc comment) is kept around for one more generation, so a
            // `jobs_for_listing` call gets a chance to report it `Terminated` before
            // it's actually pruned -- without this, it would be removed right here, in
            // the very same `create_job_handle_with_parent` call that's about to
            // dispatch the `jobs` job that would otherwise have reported it. Bounded by
            // `terminated_snapshot_age` (see `MAX_TERMINATED_SNAPSHOT_AGE`) so a
            // snapshot nobody ever consumes doesn't keep this entry around forever.
            0 if jd.terminated_snapshot.is_some()
                && jd.terminated_snapshot_age < MAX_TERMINATED_SNAPSHOT_AGE =>
            {
                jd.terminated_snapshot_age += 1;
                true
            }
            0 => {
                dead_ids.insert(jd.id);
                false
            }
            _ => true,
        }
    });
    if !dead_ids.is_empty() {
        for jd in data.jobs.iter_mut() {
            if jd.parent.is_some_and(|p| dead_ids.contains(&p)) {
                jd.parent = None;
            }
        }
    }
}
