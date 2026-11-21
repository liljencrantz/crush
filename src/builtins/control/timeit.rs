use crate::lang::command::Command;
use crate::lang::errors::{CrushResult, terminate};
use crate::lang::job_control::{ChannelBasedController, StreamControlMessage};
use crate::lang::pipe::pipe;
use crate::data::table::ColumnFormat;
use crate::lang::pipe::TableStreamReader;
use crate::lang::pretty::PrettyPrinter;
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::Value;
use chrono::{Duration, Local};
use crossbeam::channel::{Receiver, bounded, select};
use signature::signature;
use std::sync::Arc;

#[signature(
    control.timeit,
    short = "Execute a command many times and estimate the execution time.",
    long = "Every run's own output is discarded by default -- it's the timing that",
    long = "matters, and printing (or even draining) it once per run, possibly",
    long = "thousands of times over, would either flood the terminal or cost real time",
    long = "of its own. Pass `--verbose` to print every run's output instead, the same",
    long = "way `echo` would.",
    example = "timeit {files|sort size}",
    example = "timeit --verbose {ls}",
)]
pub struct TimeIt {
    #[description("the command to time.")]
    it: Command,

    #[description(
        "the number of runs in each repeat. If unspecified, timeit will repeat enough times for each batch to take roughly 0.4 seconds."
    )]
    number: Option<usize>,

    #[description("repeat count. The average speed in the fastest repeat will be returned.")]
    #[default(5usize)]
    repeat: usize,

    #[description("print every run's own output instead of silently discarding it.")]
    #[default(false)]
    verbose: bool,
}

/// Blocks until `done` produces the timed run's own result, while still reacting to
/// `control` the same way `schedule`'s own `wait_for_command` does: Pause blocks this
/// thread (not the timed run's own thread, which keeps running) until Resume or
/// Terminate, and Terminate aborts immediately without waiting for the run to actually
/// finish. This is what makes `timeit` responsive to job control even while a single
/// timed invocation is still in flight, not just in the gaps between repeats.
fn wait_for_run(
    done: &Receiver<CrushResult<()>>,
    control: &Receiver<StreamControlMessage>,
) -> CrushResult<()> {
    select! {
        recv(done) -> res => match res {
            Ok(inner) => inner,
            Err(err) => Err(err.into()),
        },
        recv(control) -> message => match message {
            Ok(StreamControlMessage::Terminate) => terminate(),
            Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) => {
                wait_for_run(done, control)
            }
            Ok(StreamControlMessage::Pause) => {
                loop {
                    match control.recv() {
                        Ok(StreamControlMessage::Terminate) => return terminate(),
                        Ok(StreamControlMessage::Resume)
                        | Ok(StreamControlMessage::ResumeForeground) => break,
                        Ok(StreamControlMessage::Pause) => {}
                        Err(_) => return terminate(),
                    }
                }
                wait_for_run(done, control)
            }
            Err(err) => Err(err.into()),
        },
    }
}

pub fn time_run(
    it: &Command,
    context: &CommandContext,
    control: &Receiver<StreamControlMessage>,
    verbose: bool,
) -> CrushResult<Duration> {
    let (sender, reciever) = pipe();

    let handle = context.command_handle().clone();
    let global_state = context.global_state.clone();
    let c = context.global_state.threads().spawn(
        "output consumer",
        &context.next_command_handle(),
        move || {
            let res = reciever.recv()?;
            if verbose {
                // Same mechanism `echo` itself uses: handles every value type
                // correctly, including a `BinaryInputStream` (see below), by
                // printing it on its own tracked thread rather than here directly.
                let pretty = PrettyPrinter::new_tracked(
                    global_state.printer().clone(),
                    global_state.format_data(),
                    global_state.threads().clone(),
                    handle,
                    global_state.clone(),
                );
                pretty.print_value(res, &ColumnFormat::None);
            } else {
                match res {
                    // `cmd`'s own non-tty branch (the one `timeit` always exercises,
                    // since it redirects `it`'s output into this very pipe rather
                    // than the real terminal) sends its child process's stdout as
                    // exactly this, immediately after spawning it -- *before*
                    // waiting for the child to exit (see `cmd_internal`,
                    // src/builtins/control/cmd.rs). It's backed by a real OS pipe
                    // with a bounded kernel buffer (~64KB): nothing reads it,
                    // nothing disconnects it, and the child just blocks on its own
                    // `write()` to stdout once that buffer fills, forever.
                    // Confirmed directly: `timeit {cargo build}` deadlocked the
                    // first time one repeat's own build produced more output than
                    // that buffer -- `cmd_internal`'s own wait-for-exit never
                    // returned, and `timeit` hung on that repeat forever, leaving
                    // an orphaned, deadlocked `cargo` process behind (still holding
                    // its own build lock) once something eventually killed
                    // `timeit` itself.
                    Value::BinaryInputStream(mut reader) => {
                        std::io::copy(&mut reader, &mut std::io::sink())?;
                    }
                    // Its own producer -- the pipeline stage still running on its
                    // own thread, not `it` itself if `it` is a multi-stage pipeline
                    // -- can likewise be left blocked, waiting on this reader to
                    // actually poll it (or register a controller the way
                    // `Value::stream()`'s own `TableInputStream` arm does, which
                    // nothing else here ever does for it), rather than cleanly
                    // disconnecting the moment nothing wants its rows. A `List`/
                    // `Table`/`Dict`/etc. is already a complete, in-memory value
                    // with no live producer on the other end to ever block, so
                    // those are the ones safe to just drop.
                    Value::TableInputStream(mut stream) => {
                        while stream.next_row()?.is_some() {}
                    }
                    _ => {}
                }
            }
            Ok(())
        },
    )?;

    let start_time = Local::now();
    // Each repeat must be a genuinely fresh invocation, not a reuse of `context`'s own
    // `input` -- `context.input` (typically `empty_channel()`) is deliberately single-shot
    // (one pre-loaded value, sender dropped right after), which is correct for an ordinary
    // one-shot job but breaks the moment the same context is reused for a second run: an
    // external command (`cmd_internal`'s non-tty branch) reads its input exactly once via
    // `context.input.recv()?`, so the second repeat found that channel already drained and
    // disconnected. `context.empty()` gives every repeat its own fresh input (and clears
    // arguments/this the same way `with_args(vec![], None)` did), only overriding `output`.
    //
    // Run on its own thread, raced against `control` via `wait_for_run`, rather than
    // called directly on this thread: `it` is arbitrary user-supplied code that can
    // block for as long as it likes, and without this, nothing here would ever notice
    // a `pause`/`terminate` sent to this job until that one run happened to finish on
    // its own.
    let local_it = it.clone();
    let local_context = context.empty().with_output(sender);
    let (done_sender, done_receiver) = bounded(1);
    let run_handle = context.global_state.threads().spawn(
        "timeit:run",
        &context.next_command_handle(),
        move || {
            let res = local_it.eval(local_context);
            let _ = done_sender.send(res);
            Ok(())
        },
    )?;
    wait_for_run(&done_receiver, control)?;
    context
        .global_state
        .printer()
        .handle_error(context.global_state.threads().join_one(run_handle.id()));
    // NOT a signal that the real external process `it` spawned has exited: `cmd`'s own
    // non-tty branch (see cmd.rs) sends its stdout value *immediately* after spawning,
    // before it ever waits for that process -- and a closure's own last-statement
    // dispatch (`Closure::eval_inner`) forwards a streamed value onward the same way,
    // without waiting for the job behind it to finish either. So `run_handle` finishing
    // here says nothing about how long the real process underneath has left to run --
    // confirmed directly: detaching `c` (the thread draining that stdout) on the same
    // reasoning as `cmd`'s own stderr thread (see cmd_internal) made `timeit` report a
    // few hundred ms for a command that genuinely took tens of seconds, every time,
    // not just for an orphan-held pipe. A plain, blocking join is the only correct
    // thing here: however long `it` actually takes is `c`'s own drain time too.
    context
        .global_state
        .printer()
        .handle_error(context.global_state.threads().join_one(c.id()));
    // Draining `it`'s own result value (just above) only covers `it`'s own *result* --
    // not every thread its own job spawned along the way. `local_it.eval` runs `it` as
    // a fresh, nested job (a child of this `timeit` invocation's own job -- confirmed
    // directly, via instrumented logging, that `cmd`'s own stderr-reporting thread
    // (cmd_internal, see cmd.rs) is registered under a *different* job id than this
    // one), and that job's own result value can be forwarded, same as above, before
    // every thread registered under it has actually finished -- `cmd`'s own stderr
    // thread writes its warning to $crush.warn.list *after* sending stdout, so by the
    // time this function returns, that write may not have happened yet. Confirmed
    // directly as the cause of tests/cmd_stderr_reported_as_warning.crush's own
    // intermittent failure under full-suite load: the warning was always written
    // correctly, just not always before the test's own very next statement checked for
    // it. `jobs()` (live jobs only, not `jobs_for_listing`'s one-time-report snapshot)
    // finds any such child job by its own `parent` field and waits for it the same way
    // `exit`'s "are there other jobs" check would notice one still running.
    for child in context.global_state.jobs() {
        if child.parent == Some(context.command_handle().job_handle.id()) {
            context
                .global_state
                .printer()
                .handle_error(context.global_state.threads().join_job(child.id));
        }
    }
    let end_time = Local::now();
    Ok(end_time - start_time)
}

fn repeatn(
    it: &Command,
    context: &CommandContext,
    n: usize,
    control: &Receiver<StreamControlMessage>,
    verbose: bool,
) -> CrushResult<Duration> {
    let mut times = Vec::new();
    for _ in 0..n {
        times.push(time_run(it, context, control, verbose)?);
    }
    let sum: Duration = times.iter().fold(Duration::seconds(0), |a, b| a + *b);
    Ok(sum / (times.len() as i32))
}

fn timeit(mut context: CommandContext) -> CrushResult<()> {
    let cfg: TimeIt = TimeIt::parse(context.remove_arguments(), &context.global_state.printer())?;
    let output = context.output.clone();
    let mut repeat_times = Vec::new();

    let (control_sender, control_receiver) = bounded(1);
    let control = Arc::from(ChannelBasedController::new(control_sender));
    context.command_handle().register(control);

    let number = match cfg.number {
        Some(n) => n,
        None => {
            // Never verbose, regardless of `--verbose`: calibration exists purely to
            // find a batch size, not to show the user anything, and doubling means
            // it can run many more times than `cfg.repeat` ever would -- printing
            // all of that would be noise, not the output `--verbose` is for.
            let mut n = 1usize;
            while repeatn(&cfg.it, &context, n, &control_receiver, false)? * (n as i32)
                < Duration::milliseconds(400)
            {
                n *= 2;
            }
            n
        }
    };
    for _ in 0..cfg.repeat {
        repeat_times.push(repeatn(
            &cfg.it,
            &context,
            number,
            &control_receiver,
            cfg.verbose,
        )?);
    }
    let tm = repeat_times
        .into_iter()
        .min()
        .ok_or("Failed to run command")?;

    output.send(Value::Duration(tm))
}
