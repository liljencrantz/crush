use crate::lang::ast::location::Location;
use crate::lang::ast::source::Source;
/// An executable pipeline of one or more commands.
use crate::lang::command_invocation::CommandInvocation;
use crate::lang::errors::{CrushResult, terminate};
use crate::lang::job_control::{
    OnControlDisconnect, StreamControlMessage, block_while_paused, new_controller,
};
use crate::lang::pipe::{last_element, pipe};
use crate::lang::state::contexts::JobContext;
use crate::lang::state::handles::JobHandle;
use crate::lang::threads::JobThreads;
use crate::lang::value::Value;
use crossbeam::channel::{Receiver, select};
use std::fmt::{Display, Formatter};
use crate::util::repr::Repr;
use std::sync::Arc;

/// Registers a fresh job-control channel against `handle`'s own next command
/// handle, returning the receiving half for whatever needs to race against it --
/// the "new control channel + controller" boilerplate shared by both of
/// `Job::eval`'s own "wait for this job's real result, but let a Pause/Terminate
/// interrupt the wait" call sites below.
fn register_control_receiver(handle: &JobHandle) -> Receiver<StreamControlMessage> {
    let (control_receiver, controller) = new_controller();
    handle.next_command_handle().register(controller);
    control_receiver
}

/// An executable pipeline of one or more commands.
#[derive(Clone)]
pub struct Job {
    // Arc<[_]>, not Vec -- a Job is cloned on every dispatch of the job that defines it
    // (see Job::eval's own callers), and a plain Vec clone copies every
    // CommandInvocation in the pipeline every time. An Arc clone is a refcount bump.
    // Arc, not Rc: Job ends up embedded in Closure (via ClosureDefinition/JobDefinition/
    // JobListDefinition), which must stay Send + Sync to be usable as a Command
    // (Arc<dyn CrushCommand + Send + Sync>) -- see that type's own doc comment.
    commands: Arc<[CommandInvocation]>,
    source: Source,
    /// True only for a job written with a trailing `&` (e.g. `seq 100 | $pipe.write &`).
    /// A background job is its own independent execution context: `eval()` dispatches
    /// its real last stage same as any other job, but returns immediately rather than
    /// waiting on it (or any earlier stage) to finish, registering its eventual result
    /// for later retrieval via `fg`. See `eval()`.
    is_background: bool,
}

impl Job {
    pub fn location(&self) -> Location {
        self.source.location()
    }

    pub fn source(&self) -> &Source {
        &self.source
    }

    pub fn new(commands: Vec<CommandInvocation>, source: Source, is_background: bool) -> Job {
        Job {
            commands: Arc::from(commands),
            source,
            is_background,
        }
    }

    /// Whether this job, as a whole, necessarily spawns a thread -- a single-command
    /// job just reads that command's own precomputed `can_block` (see
    /// `CommandInvocation::can_block`, filled in once at construction time, never
    /// recomputed here); a multi-stage pipeline always does, since every stage but the
    /// last needs its own thread to run concurrently regardless of whether any one of
    /// them individually blocks.
    pub fn can_block(&self) -> bool {
        if self.commands.len() == 1 {
            self.commands[0].can_block()
        } else {
            true
        }
    }

    pub fn commands(&self) -> &[CommandInvocation] {
        &self.commands
    }

    pub fn is_background(&self) -> bool {
        self.is_background
    }

    /// Evaluate this job in the specified context.
    ///
    /// Returns every `ThreadHandle` still outstanding for this job's own stages once
    /// this call returns -- empty whenever this function already joined everything
    /// itself (including every "left running independently" case: background, paused,
    /// or a benign early exit), non-empty only in the deferred-capture case just below,
    /// where the caller (ultimately `GlobalState::recv_job_result`) is the one actually
    /// responsible for joining them, once a returned stream is drained. Holding these
    /// -- rather than letting them drop here -- is what keeps `ThreadStore::reap`'s
    /// unscoped sweep from racing that later, deliberate join and silently discarding a
    /// real error as a plain disconnection instead (see `ThreadHandle`'s own doc
    /// comment).
    pub fn eval(&self, context: JobContext) -> CrushResult<JobThreads> {
        context.set_name(self.source.clone());
        if self.is_background {
            // Before *any* stage dispatches -- a closure in an earlier pipeline stage
            // creates nested jobs too, and they inherit this at creation time (see
            // `JobData::backgrounded`).
            context.global_state.set_backgrounded(context.handle.id(), true);
        }
        let mut handles = JobThreads::new();
        let mut input = context.input.clone();
        let last_command_idx = self.commands.len() - 1;
        for call_def in self.commands[..last_command_idx].iter() {
            let (output, next_input) = pipe();
            match call_def.eval(context.with_io(input, output)) {
                Ok(handle) => handles.extend(handle),
                // Same as the join loop below: a stage running synchronously in this
                // thread (rather than its own spawned one) can still hit a SendError
                // while writing to a downstream stage that already stopped reading
                // (e.g. `head`/`take` truncating the stream) -- benign, not a real
                // failure.
                Err(e) if e.is_send_disconnected() => return Ok(JobThreads::new()),
                Err(e) => return Err(e),
            }
            input = next_input;

            if context.scope.is_stopped() {
                return Ok(JobThreads::new());
            }
        }

        if context.scope.is_stopped() {
            return Ok(JobThreads::new());
        }

        let last_call_def = &self.commands[last_command_idx];

        if self.is_background {
            // A background job is its own independent execution context: dispatch the
            // pipeline's real last stage exactly as normal, but don't wait for it --
            // or any earlier stage -- to actually finish; that's the entire point of
            // `&`. `last_call_def.eval(...)?` only ever reports a *synchronous* failure
            // to even start (e.g. a bad argument); the real work, and any failure in
            // it or in an earlier stage, is deliberately left running unjoined. Its
            // eventual result goes to the background-job registry instead, for later
            // retrieval via `fg`, and this job returns immediately. Every handle
            // collected so far is deliberately dropped here, not threaded onward: a
            // background job nobody ever `fg`s again is exactly the case
            // `ThreadStore::reap`'s own courtesy error-reporting exists for.
            let (last_output, last_input) = last_element();
            last_call_def.eval(context.with_io(input, last_output))?;
            let job_id = context.handle.id();
            context.global_state.add_background_job(job_id, last_input);
            context.output.send(Value::from(job_id))?;
            return Ok(JobThreads::new());
        }

        // `can_block()` returning `false` here is a guarantee, not just a safe
        // conservative answer (see `CommandInvocation::can_block`'s own comment, and
        // `eval_command`'s matching real dispatch decision that it mirrors): the last
        // stage is certain to run synchronously, in this thread, with no thread ever
        // spawned for it. With nothing async happening, there is nothing a `Pause`
        // message could interrupt and nothing to race -- the whole point of the
        // dedicated `last_output`/`last_input` pipe below is to let `Job::eval` race
        // the job's real result against a pause and decide, after the fact, whether to
        // forward it to `context.output` or stash it for `fg`/`bg` instead. None of
        // that applies here, so skip allocating that pipe entirely and have the last
        // stage send straight to the job's real destination -- exactly like every
        // non-last stage in the loop above already does for its own downstream pipe.
        if !last_call_def.can_block() {
            let res: CrushResult<()> =
                match last_call_def.eval(context.with_io_foreground(input, context.output.clone())) {
                    Ok(handle) => {
                        handles.extend(handle);
                        Ok(())
                    }
                    // Same as the per-stage loop above: `context.output` can already be
                    // disconnected (e.g. a `head`/`take` downstream that stopped reading
                    // early), and that's benign here too, not a real failure.
                    Err(e) if e.is_send_disconnected() => return Ok(JobThreads::new()),
                    Err(e) => Err(e),
                };

            if !context.output.is_pipeline() || res.is_err() {
                context.global_state.threads().join_job(context.handle.id())?;
                return res.map(|_| JobThreads::new());
            }
            return res.map(|_| handles);
        }

        let (last_output, last_input) = if context.output.is_pipeline() {
            pipe()
        } else {
            last_element()
        };
        let mut last_stage_spawned = false;
        let res: CrushResult<()> = match last_call_def.eval(context.with_io_foreground(input, last_output)) {
            Ok(handle) => {
                last_stage_spawned = handle.is_some();
                handles.extend(handle);
                Ok(())
            }
            Err(e) => Err(e),
        };

        // Race the job's own final value against a pause of this job (e.g. Ctrl-Z):
        // without this, a job that gets paused mid-flight never sends anything here
        // (its worker thread just sits suspended until resumed), so a plain `recv()`
        // would leave the calling thread -- for a plain top-level statement, the
        // interactive session's own main thread -- blocked forever, unable to ever
        // return to the prompt so the user could type `fg`/`bg` in the first place.
        // Only actually needed when the last stage really did spawn a thread above --
        // nothing async is happening otherwise, so there's nothing a `Pause` message
        // could even interrupt, and a plain `recv` is exactly as capable without an
        // `unbounded()` channel or a controller registration.
        let recv_result = if last_stage_spawned {
            let control_receiver = register_control_receiver(&context.handle);
            last_input.recv_or_pause(&control_receiver)
        } else {
            last_input.recv().map(Some)
        };
        // If the last stage's own result is a table stream and `context.output` is
        // specifically the interactive session's own pretty-printer (see
        // `ValueSender::is_printer`'s own doc comment for why that exact check, not
        // `!context.output.is_pipeline()`) -- register interest in knowing when the
        // printer has fully drained *this specific stream* (see `StreamId`'s own doc
        // comment), and tag it with this job's producer info (same mechanism
        // `GlobalState::recv_job_result` already uses for the command-substitution
        // case) -- both *before* sending it anywhere: a printer that drains and
        // notifies quickly could otherwise race ahead of the registration, and a
        // stream handed off before being tagged could reach disconnection with
        // nothing able to recover a real trailing producer error from it. Read below,
        // past the `match`, by the code that waits on this instead of the old
        // unconditional `join_job`: that call only ever waited for the *producer*
        // thread to exit, which says nothing about whether the printer (a separate,
        // untracked thread -- see `PrettyPrinter::spawn_print`'s own doc comment for
        // the singleton pretty-printer specifically) has actually finished printing
        // it -- confirmed directly, both as a real bug (a printed table could
        // genuinely still be mid-print when the next prompt appeared) and as the
        // reason an earlier attempt at this fix (polling whether the producer thread
        // had exited yet, give or take a timeout) was never going to be reliable:
        // *that* was always the wrong question to ask.
        let mut stream_wait: Option<Receiver<()>> = None;
        let mut value_printed: Option<Receiver<()>> = None;
        match recv_result {
            Ok(Some(v)) => {
                let v = if context.output.is_printer() {
                    match v {
                        Value::TableInputStream(stream) => {
                            stream_wait =
                                Some(context.global_state.register_stream_listener(stream.id()));
                            stream.with_producer_job(
                                context.handle.clone(),
                                context.global_state.threads().clone(),
                                std::mem::take(&mut handles),
                            );
                            Value::TableInputStream(stream)
                        }
                        Value::BinaryInputStream(reader) => {
                            // Unlike a table stream, a `BinaryInputStream` has no
                            // field of its own to carry a stable id -- it's just
                            // `Box<dyn BinaryReader + Send + Sync>` -- so it's
                            // wrapped first (see `binary::identify`'s own doc
                            // comment) to give it one, *before* registering that
                            // id and tagging the producer, same ordering reason
                            // as the table-stream case above.
                            let mut identified = crate::lang::data::binary::identify(reader);
                            stream_wait = Some(
                                context
                                    .global_state
                                    .register_stream_listener(identified.id()),
                            );
                            identified.set_producer_job(
                                context.handle.clone(),
                                context.global_state.threads().clone(),
                                std::mem::take(&mut handles),
                            );
                            Value::BinaryInputStream(identified)
                        }
                        other => other,
                    }
                } else {
                    v
                };
                let is_stream = matches!(
                    v,
                    Value::TableInputStream(_) | Value::BinaryInputStream(_)
                );
                context.output.send(v)?;
                // Any other value is printed on the pretty-printer's own thread
                // too, after `send` has already returned, so this statement isn't
                // done until that has finished either: otherwise the next prompt
                // can put the terminal into raw mode while a large value is still
                // being written, and the rest of it comes out with bare newlines
                // (a "staircase"). Read after `send`, so it covers this value.
                if !is_stream {
                    value_printed = context.output.printed_signal();
                }
            }
            Ok(None) => {
                // Paused. Treat exactly like an explicit `&`: the job is left running
                // (or, having been sent SIGSTOP, sits suspended) independently, and its
                // eventual result is retrieved later via `fg`/`bg` instead of by this
                // call ever returning it. (`GlobalState::pause` has already marked it
                // as no longer holding the foreground -- see `JobData::backgrounded`.)
                // Same reasoning as the background case above for dropping `handles`
                // here rather than threading them onward.
                let job_id = context.handle.id();
                context.global_state.add_background_job(job_id, last_input);
                return Ok(JobThreads::new());
            }
            Err(_) => {}
        }

        // Join every thread still registered under this job now that the pipeline has
        // finished, so a genuine failure (not just the expected "downstream stopped
        // reading early", e.g. a `head`/`take` truncating a stream) surfaces as this
        // job's own failure instead of vanishing on a thread nobody ever joined, and so
        // this statement isn't considered done -- letting a caller like `source()` move
        // on to whatever comes next -- while a stage is still producing output. Every
        // stage of this job shares one `job_id` (see `with_io`, which always clones
        // `handle` rather than creating a new one), and a command can register more
        // threads under it beyond the ones `Job::eval` itself spawned -- e.g. `echo`
        // prints a stream value on a thread of its own (see `PrettyPrinter::spawn_print`)
        // that must finish before `echo`'s statement is considered complete, same as any
        // other stage. `join_job` catches all of them, not just the ones this function
        // spawned directly. Joined after computing `res`/forwarding the last stage's
        // output, not before, so pipeline stages still run concurrently rather than
        // blocking on each other in sequence.
        //
        // Only done when `context.output` isn't itself a pipeline sender, i.e. when this
        // job's result is going straight to something already being drained live (a
        // top-level job's output, or another job's non-substitution stage) -- not when
        // it's being captured as a value (e.g. this job is itself the body of a `$(...)`
        // substitution, or a non-last stage of one). In the capture case, an earlier
        // stage that's a streaming passthrough (not one that fully consumes its own
        // input before producing output, e.g. `rename` as opposed to `count`) can still
        // be blocked on its *own* downstream backpressure at this point, because nothing
        // has started reading the substitution's overall result yet -- the caller who
        // will eventually drain it hasn't even gotten it back. Waiting here would mean
        // waiting on a thread that can only be unblocked by a reader this code is itself
        // blocking. Left unjoined in that case: it's exactly this job's `job_id` the
        // eventual caller (e.g. `GlobalState::recv_job_result`) uses to join every thread
        // under it -- immediately if the capture itself fails, or later, once a returned
        // stream is actually drained to the end, if it doesn't (see that function's and
        // `TableInputStream::recv`'s own doc comments). Nothing is lost here, just
        // deferred to whoever is actually able to safely wait for it.
        //
        // The one exception is a failing capture: if `res` (the last stage's own
        // dispatch/synchronous-run result) is already an error, join now even though
        // `context.output` is a pipeline sender. If the last stage is synchronous (e.g.
        // `echo`, can_block=false) and an *earlier* async stage is the real reason --
        // its own input simply disconnected once that earlier stage errored out and
        // stopped sending, e.g. `median | echo` when `median` hits a NaN -- `res` here
        // is only echo's generic disconnection error, not median's real one, and nothing
        // above ever routes this through GlobalState::recv_job_result for job_id to be
        // checked. Check it now: by the time the last stage could even observe a
        // disconnection, any earlier stage that was going to fail must have already
        // finished, so this is never a blocking wait on something still legitimately
        // running.
        if !context.output.is_pipeline() || res.is_err() {
            match stream_wait {
                // Wait for the printer's own notification instead of joining this
                // job's threads directly -- `handles` was already moved into the
                // stream's own producer tag above, so there's nothing left here for
                // `join_job` to usefully wait on anyway, and the producer thread it
                // would otherwise block on is explicitly allowed to keep running for
                // as long as the printer is still legitimately consuming its output.
                Some(done) => {
                    let control_receiver = register_control_receiver(&context.handle);
                    wait_for_stream(&done, &control_receiver)?;
                }
                // Every thread this job spawned has now either already been joined
                // above (an earlier stage, via `join_job`) or is about to be;
                // `handles` has nothing left to protect, so it's fine to let it drop
                // once this returns.
                None => {
                    context.global_state.threads().join_job(context.handle.id())?;
                    if let Some(printed) = value_printed {
                        let control_receiver = register_control_receiver(&context.handle);
                        wait_for_stream(&printed, &control_receiver)?;
                    }
                }
            }
            return res.map(|_| JobThreads::new());
        }

        res.map(|_| handles)
    }
}

/// Blocks until `done` signals that the pretty-printer has fully drained the
/// stream `Job::eval` registered it for, racing against `control` the same way
/// `interruptible_sleep`/schedule.rs's own `wait_for_command` do: `Pause` blocks
/// this thread (not the printer's own, which keeps draining/printing regardless)
/// until `Resume`/`ResumeForeground`, and `Terminate` aborts immediately without
/// waiting for the stream to actually finish printing. This is what makes a bare
/// top-level statement whose result is a stream that never ends on its own (e.g.
/// `schedule` with no bound on its input) interruptible via Ctrl-C/Ctrl-Z instead
/// of blocking the session forever: nothing about `done` itself has a timeout,
/// deliberately, since there's no reliable way to tell "this is just slow" apart
/// from "this is never finishing" by watching a clock.
fn wait_for_stream(done: &Receiver<()>, control: &Receiver<StreamControlMessage>) -> CrushResult<()> {
    select! {
        recv(done) -> res => { let _ = res; Ok(()) }
        recv(control) -> message => match message {
            Ok(StreamControlMessage::Terminate) => terminate(),
            Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) => {
                wait_for_stream(done, control)
            }
            Ok(StreamControlMessage::Pause) => {
                block_while_paused(control, OnControlDisconnect::Terminate)?;
                wait_for_stream(done, control)
            }
            Err(err) => Err(err.into()),
        },
    }
}

impl Repr for Job {
    fn repr(&self) -> CrushResult<String> {
        let pipeline = self
            .commands
            .iter()
            .map(|c| c.repr())
            .collect::<CrushResult<Vec<_>>>()?
            .join(" | ");
        Ok(if self.is_background { format!("{} &", pipeline) } else { pipeline })
    }
}

impl Display for Job {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let mut first = true;
        for c in self.commands.iter() {
            if first {
                first = false;
            } else {
                f.write_str(" | ")?;
            }
            c.fmt(f)?;
        }
        Ok(())
    }
}
