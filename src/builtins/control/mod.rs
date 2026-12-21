use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::ast::lexer::LanguageMode;
use crate::lang::command::Command;
use crate::lang::command::OutputType::Known;
use crate::lang::command::OutputType::Unknown;
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::command_invocation::resolve_external_command;
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::{
    CrushResult, assertion_error, command_error, terminate as terminate_error, throw_error,
};
use crate::lang::job_control::{ChannelBasedController, StreamControlMessage};
use crate::lang::pipe::{ValueReceiver, black_hole, empty_channel, pipe};
use crate::lang::signature::files::{Files, into_paths};
use crate::lang::state::contexts::{CommandContext, JobContext};
use crate::lang::state::handles::JobType::Background;
use crate::lang::state::id::JobId;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::{value::Value, value::ValueType};
use chrono::{Duration, Local};
use crossbeam::channel::{Receiver, bounded, select, unbounded};
use rand::RngExt;
use signature::signature;
use std::path::PathBuf;
use std::sync::Arc;
use crate::lang::signature::text::Text;
use crate::util::interruptible_sleep::interruptible_sleep;

mod cmd;
mod r#for;
mod help;
mod r#if;
mod r#loop;
mod r#match;
mod schedule;
mod timeit;
mod timer;
mod r#try;
mod r#while;

/// Waits for `done` (a background job's own completion signal) while also servicing
/// `control` (pause/resume/terminate requests) -- shared by `schedule.rs`'s own
/// `wait_for_command` and `timeit.rs`'s own `wait_for_run`, which were otherwise
/// structurally identical recursive `select!` loops.
pub(super) fn wait_for_done(
    done: &Receiver<CrushResult<()>>,
    control: &Receiver<StreamControlMessage>,
) -> CrushResult<()> {
    select! {
        recv(done) -> res => match res {
            Ok(inner) => inner,
            Err(err) => Err(err.into()),
        },
        recv(control) -> message => match message {
            Ok(StreamControlMessage::Terminate) => terminate_error(),
            Ok(StreamControlMessage::Resume) | Ok(StreamControlMessage::ResumeForeground) => {
                wait_for_done(done, control)
            }
            Ok(StreamControlMessage::Pause) => {
                loop {
                    match control.recv() {
                        Ok(StreamControlMessage::Terminate) => return terminate_error(),
                        Ok(StreamControlMessage::Resume)
                        | Ok(StreamControlMessage::ResumeForeground) => break,
                        Ok(StreamControlMessage::Pause) => {}
                        Err(_) => return terminate_error(),
                    }
                }
                wait_for_done(done, control)
            }
            Err(err) => Err(err.into()),
        },
    }
}

#[signature(
    control.r#break,
    can_block = false,
    short = "Break execution of a loop.",
    output = Known(ValueType::Empty))]
struct Break {}

fn r#break(context: CommandContext) -> CrushResult<()> {
    context.scope.do_break()?;
    context.output.empty()
}

#[signature(
    control.r#return,
    can_block = false,
    short = "Break execution of a closure command and optionally return a value.",
    long = "The `return` command can only be used when inside of a closure command. Closure blocks can not break early using the `return` command. Do note that you can use the `return` command inside of a closure block which is nested arbitrarily deeply inside of a closure command, which will stop execution of all inner blocks and return the closure command.",
    output = Known(ValueType::Empty),
    example = "# Define a factorial command",
    example = "$factorial := {",
    example = "  |$number: $integer|",
    example = "  if ($number == 1) {",
    example = "    return 1",
    example = "  } else {",
    example = "    return ($number * factorial($number - 1))",
    example = "  }",
    example = "}",
    example = "# Call the command",
    example = "factorial 5"
)]
struct Return {
    #[description("the value to return.")]
    value: Option<Value>,
}

fn r#return(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Return::parse(context.remove_arguments(), context.global_state.printer())?;
    context.scope.do_return(cfg.value)?;
    context.output.empty()
}

#[signature(
    control.r#continue,
    can_block = false,
    short = "Break execution of the current iteration of a loop and continue to the next lap.",
    output = Known(ValueType::Empty))]
struct Continue {}

fn r#continue(context: CommandContext) -> CrushResult<()> {
    context.scope.do_continue()?;
    context.output.empty()
}

#[signature(
    control.assert,
    can_block = false,
    short = "Error out if the condition is false.",
    output = Known(ValueType::Empty),
    long = "Unlike assertions in some other languages, crush assert simply stops execution through",
    long = "by erroring out. This can be caught using a `try`-command; the error's `type` (as",
    long = "seen via `catch {|$e| ...}`'s `$e.type`) is always `AssertionError`, so a `catch`",
    long = "clause can filter on it specifically with `catch AssertionError {...}` (see `try`'s",
    long = "own help for more on catch filters).",
    example = "$x := 5",
    example = "assert (1 + 1 == 2)",
    example = "assert ($x > 0) \"x must be positive\"",
    example = "try { assert ($x > 0) } catch AssertionError {|$e| echo (\"not positive: {}\".format($e.message))}",
)]
struct Assert {
    #[description("the condition to check.")]
    condition: bool,
    #[description("the message to show if the condition is false.")]
    #[default("Assertion failed")]
    message: Text,
}

fn assert(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Assert = Assert::parse(context.remove_arguments(), &context.global_state.printer())?;
    if cfg.condition {
        context.output.empty()
    } else {
        // Lossy: a failed assertion must raise an `AssertionError`, even if its
        // message isn't valid UTF-8.
        assertion_error(cfg.message.to_string_total())
    }
}

#[signature(
    control.throw,
    can_block = false,
    short = "Raise a custom error, catchable and discriminable by its own error type.",
    long = "Unlike every other error in Crush, a thrown error's `type` (as seen via",
    long = "`catch {|$e| ...}`'s `$e.type`) is `error_type` itself, not a fixed name tied",
    long = "to whatever went wrong internally -- so a script or library can define and",
    long = "catch its own error categories.",
    output = Known(ValueType::Empty),
    example = "try { throw \"NotFound\" \"no such user\" } catch {|$e| assert ($e.type == \"NotFound\")}",
)]
struct Throw {
    #[description("the error's type, e.g. \"NotFound\". Visible to a catch block as `$e.type`.")]
    error_type: String,
    #[description("the error's message. Visible to a catch block as `$e.message`.")]
    message: Text,
}

fn throw(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Throw = Throw::parse(context.remove_arguments(), &context.global_state.printer())?;
    throw_error(cfg.error_type, cfg.message.as_string()?)
}

#[signature(
    control.sleep,
    can_block = true,
    needs_scope = false,
    output = Known(ValueType::Empty),
    short = "Pause execution of commands for the specified amount of time.",
    example = "sleep 10s",
)]
struct Sleep {
    #[description("the time to sleep for.")]
    duration: Duration,
}

fn sleep(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Sleep::parse(context.remove_arguments(), &context.global_state.printer())?;

    let (control_sender, control_receiver) = bounded(1);
    context
        .command_handle()
        .register(Arc::from(ChannelBasedController::new(control_sender)));

    interruptible_sleep(&cfg.duration, &control_receiver)?;

    context.output.send(Value::Empty)?;
    Ok(())
}

/// `timeout`'s own `dynamic_output`: `fn timeout`'s own body runs `command` with a
/// fresh, empty pipe as its input (`JobContext::new_nested(empty_channel(), ...)`,
/// not `timeout`'s own `input`), and sends exactly its result straight through on
/// success -- so the real output is exactly `command`'s own `output_type(Unknown)`,
/// whenever the argument resolves to a real, already-known `Command` value (true for
/// e.g. a bareword/`$`-referenced command; a closure *literal* argument like the
/// `{sleep 30s}` in `timeout 5s {sleep 30s}` doesn't resolve this way yet -- see
/// `value_def_to_argument_value`'s own doc comment, which only ever converts a
/// `ValueDefinition::Value`/`Bound` node, never a raw, unevaluated `ClosureDefinition`
/// -- so this fires far less often in practice than the runtime path it mirrors, same
/// caveat as `union`/`join`/`zip` before it).
fn timeout_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let mut seen_unnamed = 0usize;
    for arg in arguments {
        let is_command = match &arg.argument_type {
            Some(name) => name == "command",
            None => {
                let matched = seen_unnamed == 1;
                seen_unnamed += 1;
                matched
            }
        };
        if !is_command {
            continue;
        }
        return Ok(match &arg.value {
            ArgumentValue::Value(Value::Command(cmd)) => {
                match cmd.output_type(&OutputType::Unknown) {
                    Some(t) => Known(t),
                    None => Unknown,
                }
            }
            _ => Unknown,
        });
    }
    Ok(Unknown)
}

#[signature(
    control.timeout,
    can_block = true,
    output = Unknown,
    dynamic_output = timeout_dynamic_output,
    short = "Run a command, terminating it if it hasn't finished within the given duration.",
    long = "If `command` finishes before `duration` elapses, `timeout` returns its result",
    long = "normally. Otherwise, a termination signal is sent to it -- the same cooperative",
    long = "mechanism `terminate` uses, which only a command that actually checks for",
    long = "it (like `sleep`) will actually stop for; most builtins don't, and will keep",
    long = "running in the background regardless -- and `timeout` itself fails with a",
    long = "timeout error.",
    long = "",
    long = "A command left running this way isn't just background noise: crush waits for",
    long = "every spawned thread to finish before the whole session exits, so a `command`",
    long = "that never cooperates and never finishes on its own (an infinite loop, for",
    long = "example) will keep the script -- or the whole interactive session -- from",
    long = "exiting cleanly, even though `timeout` itself already returned its error.",
    example = "timeout 5s {sleep 30s}",
)]
struct Timeout {
    #[description("how long to let the command run before terminating it.")]
    duration: Duration,
    #[description("the command to run.")]
    command: Command,
}

fn timeout(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Timeout = Timeout::parse(context.remove_arguments(), &context.global_state.printer())?;

    let (child_output, child_input) = pipe();
    let job_id = context.command_handle().job_handle.id();

    // A genuinely separate, freshly nested job for the child -- not just this same job
    // reused (which `context.empty()` would give). This job's own can-block invocation
    // was itself spawned via ThreadStore::spawn, which registers a JobController under
    // this exact job/command id (see command.register(...) there); if `cfg.command`
    // were a bare, non-closure command, it would inherit that identical CommandHandle
    // and its own controller would land in the very same slot. This loop's own
    // termination calls below would then be unable to target the child without also
    // signaling this command's own outer registration -- confirmed as a real,
    // deterministically-reproducible bug (see tests/timeout_variable_duration.crush's
    // history): a stale self-directed Terminate sent while this loop is still running
    // sits queued until whoever later joins this command's own outer thread does so,
    // at which point InterruptibleJoinHandle::join()'s crossbeam::select! races it
    // against this function's real return value and can discard the real one. Giving
    // the child its own job side-steps the collision entirely, for both a closure body
    // (which already creates its own nested job or jobs regardless, via eval_inner) and
    // a bare command alike.
    // Read now, while `context` (which owns a live clone of this exact job's handle)
    // guarantees `job_id`'s entry can't have been pruned yet -- see
    // `EvalContext::parent`'s own doc comment for the race this avoids.
    let job_backgrounded = context.global_state.is_backgrounded(job_id);
    let child_job = JobContext::new_nested(
        empty_channel(),
        child_output,
        context.scope.clone(),
        context.global_state.clone(),
        context.job_type,
        job_id,
        job_backgrounded,
    );
    let child_context = child_job.command_context(&context.source, vec![], None)?;
    // command_context() clones its own output sender into child_context rather than
    // moving it, so child_job would otherwise keep an extra, unused clone of
    // child_output alive for the rest of this function -- which would keep the
    // child_output/child_input pipe looking "connected" even after the real child
    // thread (and its own real clone) exits, defeating the disconnect detection below
    // entirely.
    drop(child_job);

    let thread_id = context.global_state.threads().spawn(
        "timeout",
        &context.next_command_handle(),
        move || cfg.command.eval(child_context),
    )?;

    match child_input.recv_timeout(cfg.duration.to_std()?) {
        Ok(v) => {
            context.global_state.threads().join_one(thread_id.id())?;
            context.output.send(v)
        }
        Err(e) if e.is_disconnected() => {
            // The command finished without ever sending a value (e.g. it errored) --
            // join it to surface that real error instead of this generic one.
            context.global_state.threads().join_one(thread_id.id())?;
            Ok(())
        }
        Err(_) => {
            // `command` runs as its own freshly nested job (`child_job` above), and
            // almost always creates further nested jobs of its own too (e.g. a
            // closure's `eval_inner` does this for every statement in its body) --
            // that's where a cooperating command like `sleep` actually registers its
            // controller. Reach every job descended from `job_id` (deliberately never
            // `job_id` itself -- see child_job's own comment above for why that's not
            // just unnecessary but actively wrong). Also resent periodically for a
            // grace window: a single attempt can race a command that hasn't finished
            // registering yet (e.g. one still spinning up on its spawned thread), which
            // would otherwise lose the signal and let a cooperating command run to
            // completion anyway. A command that never registers a controller at all
            // (most builtins, which aren't interruptible the way `sleep` is) never
            // receives any of these regardless, and just keeps running in the
            // background.
            let grace = std::time::Duration::from_secs(2);
            let poll = std::time::Duration::from_millis(20);
            let grace_start = std::time::Instant::now();
            loop {
                let jobs = context.global_state.jobs();
                for j in &jobs {
                    if j.id != job_id && is_descendant_job(&jobs, job_id, j.id) {
                        let _ = context.global_state.terminate(j.id);
                    }
                }
                match child_input.recv_timeout(poll) {
                    Ok(_) => {
                        let _ = context.global_state.threads().join_one(thread_id.id());
                        break;
                    }
                    Err(e) if e.is_disconnected() => {
                        let _ = context.global_state.threads().join_one(thread_id.id());
                        break;
                    }
                    Err(_) if grace_start.elapsed() < grace => {}
                    Err(_) => break,
                }
            }
            command_error("Command timed out")
        }
    }
}

/// True if `of` is a job running as part of `ancestor`, directly or transitively (e.g.
/// a closure/block body evaluated as part of an enclosing job) -- mirrors
/// `crush.rs`'s own `is_ancestor` helper, checked the other way around.
fn is_descendant_job(
    jobs: &[crate::lang::state::handles::JobInfo],
    ancestor: crate::lang::state::id::JobId,
    of: crate::lang::state::id::JobId,
) -> bool {
    let mut current = of;
    while let Some(parent) = jobs.iter().find(|j| j.id == current).and_then(|j| j.parent) {
        if parent == ancestor {
            return true;
        }
        current = parent;
    }
    false
}

#[signature(
    control.bg,
    needs_scope = false,
    output = Known(ValueType::Empty),
    short = "Resume a paused job, letting it continue running in the background.",
    long = "Unlike a job started with a trailing `&` (which is in the background from the",
    long = "moment it starts), `bg` acts on a job that already exists and is currently",
    long = "paused (e.g. via `pause`) -- it resumes it without putting it in the",
    long = "foreground the way `fg` would.",
)]
struct Bg {
    #[description("the job id of the paused job to resume in the background.")]
    job: usize,
}

fn bg(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Bg::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.global_state.resume(cfg.job.into())?;
    context.output.send(Value::Empty)
}

#[signature(
    control.fg,
    needs_scope = false,
    short = "Return the output of a background pipeline.",
    long = "A job started with a trailing `&` runs in the background and registers its",
    long = "eventual result for later retrieval; `fg` waits for and returns that result.",
    example = "# Create a pipe",
    example = "$pipe := $($(table_input_stream value=$integer).pipe)",
    example = "# Create a job that writes 100_000 integers to the pipe and put this job in the background",
    example = "seq 100_000 | $pipe.write &",
    example = "# Create a second job that reads from the pipe and sums all the integers and put this job in the background",
    example = "$sum_job_handle := $($pipe.read | sum &)",
    example = "# Close the pipe so that the second job can finish",
    example = "$pipe.close",
    example = "# Put the sum job in the foreground",
    example = "fg $sum_job_handle",
)]
struct Fg {
    #[description("the job id of the background job to put into the foreground.")]
    job: Option<usize>,
}

/// Resumes `job_id` (it may be sitting suspended -- registered here because it was
/// paused, e.g. via Ctrl-Z, rather than started with a trailing `&`; a best-effort
/// no-op, ignored failure, for a job that was never paused or has already finished on
/// its own) and waits for its result.
///
/// The wait itself has to be pause-aware, not a plain `recv()`, for the same reason
/// `Job::eval` itself needed this fix (see its own doc comment): `resume()`/`pause()`
/// promote whatever job they touch back to the front of `current_job()`'s search (see
/// `get_job`'s `fg` parameter) -- so once this resumes `job_id`, a *second* pause (e.g.
/// another Ctrl-Z) targets `job_id` again, not this `fg` invocation's own wrapper job.
/// Without this, that second pause would reach the external process (via `job_id`'s own
/// registered controllers, e.g. `cmd::wait_for_child`) but never reach this plain
/// blocking wait, leaving it stuck on a value `job_id`'s worker thread won't produce
/// again until resumed a second time -- the same "interactive session can't get back to
/// the prompt" failure mode all over again, just one level removed.
fn wait_for_background_job(
    context: &CommandContext,
    job_id: JobId,
    v: ValueReceiver,
) -> CrushResult<Value> {
    // Registered *before* resume(), not after: a pause landing in the gap between the
    // two would otherwise reach the job's other controllers (e.g. cmd::wait_for_child,
    // which would still correctly SIGSTOP the external process) without this one ever
    // seeing it, since it wouldn't exist yet -- silently defeating the very check
    // below.
    let (control_sender, control_receiver) = unbounded();
    if let Ok(job_handle) = context.global_state.job_handle(job_id) {
        job_handle
            .next_command_handle()
            .register(Arc::from(ChannelBasedController::new(control_sender)));
    }

    // `resume_foreground`, not plain `resume`: `fg` means the job should genuinely own
    // the terminal again if it wants it (e.g. a stopped `cmd emacs &`), unlike `bg`,
    // which deliberately leaves the terminal with crush's own process group. See
    // `JobControl::resume_foreground`.
    //
    // The job now holds exactly as much of the foreground as this `fg` invocation
    // itself does (fully, from the interactive prompt; not at all, from inside a
    // backgrounded block) -- see `JobData::backgrounded`. Set before resuming, so the
    // job never runs with a stale value.
    let caller_backgrounded = context
        .global_state
        .is_backgrounded(context.command_handle().job_handle.id());
    context
        .global_state
        .set_backgrounded(job_id, caller_backgrounded);
    let _ = context.global_state.resume_foreground(job_id);

    match v.recv_or_pause(&control_receiver)? {
        Some(value) => Ok(value),
        None => {
            // Paused again while this fg was waiting. The job itself is already
            // stopped (the very pause() that woke this up already reached it); put it
            // back for a later fg/bg instead of ever returning a value for it, exactly
            // like the job's own first pause did in Job::eval.
            context.global_state.add_background_job(job_id, v);
            Ok(Value::Empty)
        }
    }
}

fn fg(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Fg::parse(context.remove_arguments(), &context.global_state.printer())?;
    match cfg.job {
        None => match context.global_state.take_last_background_job() {
            None => context.output.send(Value::Empty),
            Some((job_id, v)) => {
                let value = wait_for_background_job(&context, job_id, v)?;
                context.output.send(value)
            }
        },

        Some(id) => match context.global_state.take_background_job(id.into()) {
            None => context.output.send(Value::Empty),
            Some(v) => {
                let value = wait_for_background_job(&context, id.into(), v)?;
                context.output.send(value)
            }
        },
    }
}

static JOB_OUTPUT_TYPE: [ColumnType; 5] = [
    ColumnType::new("id", ValueType::Integer, "the job's id."),
    ColumnType::new(
        "parent",
        ValueType::OneOf(std::borrow::Cow::Borrowed(&[ValueType::Integer, ValueType::Empty])),
        "the id of the job this job is nested inside, if any.",
    ),
    ColumnType::new(
        "definition",
        ValueType::String,
        "the job's definition, i.e. the invocation that started it, as source text.",
    ),
    ColumnType::new(
        "type",
        ValueType::String,
        "whether the job is running interactively or in the background.",
    ),
    ColumnType::new(
        "status",
        ValueType::String,
        "whether the job is running, paused, or terminated.",
    ),
];

#[signature(
    control.jobs,
    can_block = false,
    short = "List running jobs.",
    output = Known(ValueType::table_input_stream(&JOB_OUTPUT_TYPE)),
    long = "All currently running jobs")]
struct Jobs {}

fn jobs(context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&JOB_OUTPUT_TYPE)?;
    // `jobs_for_listing`, not plain `jobs`: this builtin is the one place a job that
    // was just terminated (or, for an external job, observed to have died from a real
    // signal) should still be reported one last time -- see
    // `GlobalState::jobs_for_listing`'s doc comment.
    let jobs = context.global_state.jobs_for_listing();
    for job in jobs {
        output.send(Row::new(vec![
            Value::from(job.id),
            job.parent.map(Value::from).unwrap_or(Value::Empty),
            Value::from(job.definition),
            Value::from(job.job_type.to_string()),
            Value::from(job.status.to_string()),
        ]))?;
    }
    Ok(())
}

static COMMAND_OUTPUT_TYPE: [ColumnType; 5] = [
    ColumnType::new("job_id", ValueType::Integer, "the id of the job this command is running as part of."),
    ColumnType::new("command_id", ValueType::Integer, "the id of this specific command invocation."),
    ColumnType::new(
        "definition",
        ValueType::String,
        "this command's own invocation, as source text -- distinct from its job's `definition`, which is the whole job's text.",
    ),
    ColumnType::new(
        "type",
        ValueType::String,
        "whether this command is a builtin, an external process, or a closure.",
    ),
    ColumnType::new(
        "status",
        ValueType::String,
        "whether this command's job is running, paused, or terminated -- a command has no independent status of its own.",
    ),
];

#[signature(
    control.commands,
    can_block = false,
    short = "List currently executing commands.",
    output = Known(ValueType::table_input_stream(&COMMAND_OUTPUT_TYPE)),
    long = "All commands currently executing, one row per command rather than per job --",
    long = "see `jobs` for the job-level view a pipeline's several commands share.",
)]
struct Commands {}

fn commands(context: CommandContext) -> CrushResult<()> {
    let output = context.initialize_output(&COMMAND_OUTPUT_TYPE)?;
    // `ThreadStore::current_threads` is the authority on "is this command still
    // actually running" (its entries are removed as each thread finishes/is joined --
    // see threads.rs); `JobHandle::command_info` is only ever consulted to look up
    // the *identity* (definition/kind) of a command this already proves is live, not
    // to decide whether it's still running. A thread with no recorded info (e.g. an
    // internal worker a builtin spawned for its own bookkeeping -- `cmd`'s own
    // `cmd:wait`, say -- rather than a command dispatched through
    // `command_invocation.rs`'s `eval_command`) is simply not a "command" this table
    // reports, the same way an internal thread was never a "job" `jobs` reports either.
    for t in context.global_state.threads().current_threads()? {
        let Ok(job_handle) = context.global_state.job_handle(t.job_id) else {
            continue;
        };
        let Some(info) = job_handle.command_info(t.command_id) else {
            continue;
        };
        output.send(Row::new(vec![
            Value::from(t.job_id),
            Value::from(t.command_id),
            Value::from(info.definition.text()),
            Value::from(info.kind),
            Value::from(job_handle.status().to_string()),
        ]))?;
    }
    Ok(())
}

#[signature(
    control.terminate,
    needs_scope = false,
    output = Known(ValueType::Empty),
    short = "Terminate the given job.",
    long = "A job may continue running for some time after receiving a termination notification. Output pipelines produced by the job will still be readable and will contain any buffered IO already sent to the job before it received the termination notification.",
    example = "# Create a job that produces a lot of output",
    example = "$all_files := $(files --recursive /)",
    example = "# Read a few lines of output",
    example = "$all_files | head",
    example = "# Find the job id of the job we want to terminate",
    example = "jobs",
    example = "# Ask the job to terminate.",
    example = "terminate 1",
    example = "# This will output the number of buffered rows that were buffered",
    example = "$all_files | count",
)]
struct Terminate {
    #[description("the job id for the job to terminate.")]
    jid: usize,
}

fn terminate(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Terminate::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.global_state.terminate(cfg.jid.into())?;
    context.output.send(Value::Empty)
}

#[signature(
    control.pause,
    needs_scope = false,
    output = Known(ValueType::Empty),
    short = "Pause the given job.",
)]
struct Pause {
    #[description("the job id for the job to pause.")]
    jid: usize,
}

fn pause(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Pause::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.global_state.pause(cfg.jid.into())?;
    context.output.send(Value::Empty)
}

#[signature(
    control.resume,
    needs_scope = false,
    output = Known(ValueType::Empty),
    short = "Resume the given job.",
)]
struct Resume {
    #[description("the job id for the job to resume.")]
    jid: usize,
}

fn resume(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Resume::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.global_state.resume(cfg.jid.into())?;
    context.output.send(Value::Empty)
}

#[signature(
    control.exit,
    output = Known(ValueType::Empty),
    short = "Exit the shell.",
    long = "If other jobs are still running, exit fails with an error unless `force` is",
    long = "set, in which case those jobs are terminated first.",
)]
struct Exit {
    #[default(0)]
    #[description("the exit status to set for the process.")]
    status: i32,
    #[default(false)]
    #[description("terminate all running jobs.")]
    force: bool,
}

/// Every other job currently running, chosen at random -- excluding this command's own
/// job and any of its ancestors (e.g. the job list/closure `exit` itself is nested
/// inside), since those aren't "other jobs" in the sense `exit` cares about. Reuses
/// `is_descendant_job` (see above): "job.id is an ancestor of my_job_id" is exactly
/// "my_job_id is a descendant of job.id".
fn random_other_job(context: &CommandContext) -> Option<JobId> {
    let my_job_id = context.command_handle().job_handle.id();
    let jobs = context.global_state.jobs();
    let other_job_ids: Vec<JobId> = jobs
        .iter()
        .filter(|job| job.id != my_job_id && !is_descendant_job(&jobs, job.id, my_job_id))
        .map(|job| job.id)
        .collect();
    match other_job_ids.is_empty() {
        true => None,
        false => Some(other_job_ids[rand::rng().random_range(0..other_job_ids.len())]),
    }
}

fn exit(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Exit = Exit::parse(context.remove_arguments(), &context.global_state.printer())?;

    if random_other_job(&context).is_some() {
        if cfg.force {
            let stop_time = Local::now() + Duration::seconds(2);
            while let Some(job) = random_other_job(&context) {
                if Local::now() > stop_time {
                    return command_error("Failed to terminate jobs.");
                }
                let _ = context.global_state.terminate(job);
                context
                    .global_state
                    .threads()
                    .reap(context.global_state.printer());
            }
        } else {
            return command_error("There are running jobs.");
        }
    }

    context.scope.do_exit()?;
    context.global_state.set_exit_status(cfg.status as i32);
    context.output.send(Value::Empty)
}

/// A single file-or-code unit to run, after any glob/regex argument (`Files::Glob`/
/// `Regex` for `source`, `BinaryInput::Glob`/`Regex` for `eval`) has already been
/// expanded to the individual files it matched -- shared by `source` and `eval` since
/// both need the exact same "flatten first, then only the very last unit's value
/// counts" dispatch (`run_units` below), just starting from different argument types.
enum EvalUnit {
    File(PathBuf),
    String(String),
}

/// Run every unit in order; every unit but the last gets `black_hole()` instead of
/// `context.output` -- otherwise each one tries to send its own value onto the same
/// real, bounded(1) `context.output` in turn, with nothing ever draining it in between
/// (see tests/source_multiple_files.crush). Only the last unit's own last statement (or
/// an earlier `return`, once it unwinds this far) becomes the real result.
fn run_units(units: &[EvalUnit], context: &CommandContext) -> CrushResult<()> {
    let last_idx = units.len().saturating_sub(1);
    for (idx, unit) in units.into_iter().enumerate() {
        let unit_output = if idx == last_idx {
            context.output.clone()
        } else {
            black_hole()
        };
        match unit {
            EvalUnit::File(path) => {
                crate::execute::file(
                    &context.scope,
                    &path,
                    &unit_output,
                    &context.global_state,
                    false,
                )?;
            }
            EvalUnit::String(string) => {
                crate::execute::string(
                    &context.scope,
                    &string,
                    LanguageMode::Command,
                    &unit_output,
                    &context.global_state,
                    Background,
                    false,
                )?;
            }
        }
    }
    Ok(())
}

#[signature(
    control.source,
    short = "Evaluate one or more files into current crush session.",
    long = "The return value of `source` is the value of the last command actually",
    long = "executed in the sourced file(s) -- either the last top-level statement, or an",
    long = "earlier `return` (which also stops the rest of the input from running, same",
    long = "as inside a closure). Every other statement's value is discarded.",
    long = "",
    long = "When sourcing multiple files in one call, only the very last one's own return",
    long = "value (by the same rule) becomes `source`'s return value -- every earlier",
    long = "file is still run to completion (including any of its own side effects), but",
    long = "its own return value is discarded. A glob or regex argument counts each file",
    long = "it matches separately for this purpose: the last file matched wins, not the",
    long = "last argument given.",
    example = "source *.crush"
)]
struct Source {
    #[unnamed()]
    #[description("the files to source.")]
    files: Vec<Files>,
}

fn source(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Source = Source::parse(context.remove_arguments(), &context.global_state.printer())?;
    let units: Vec<_> = into_paths(cfg.files)?
        .into_iter()
        .map(EvalUnit::File)
        .collect();
    run_units(&units, &context)
}

#[signature(
    control.eval,
    short = "Evaluate a string or binary blob of crush code.",
    long = "The return value of `eval` is the value of the last command actually",
    long = "executed in `input` -- either the last top-level statement, or an earlier",
    long = "`return` (which also stops the rest of the input from running, same as",
    long = "inside a closure). Every other statement's value is discarded.",
    example = "eval \"echo hello\""
)]
struct Eval {
    #[unnamed()]
    #[description("the code to evaluate.")]
    input: Text,
}

fn eval(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Eval = Eval::parse(context.remove_arguments(), &context.global_state.printer())?;
    run_units(&[EvalUnit::String(cfg.input.as_string()?)], &context)
}

#[signature(
    control.which,
    needs_scope = false,
    short = "Find the path of an executable.",
    long = "`which` searches the directories of the `$crush.env[PATH]` environment variable list for the specified command and returns the path to the first match.",
    output = Known(ValueType::String),
    example = "# Returns \"/bin/ps\"",
    example = "which ps",
)]
struct Which {
    #[description("the name of the command to find.")]
    command: Text,
}

fn which(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Which::parse(context.remove_arguments(), &context.global_state.printer())?;
    let command = cfg.command.as_string()?;
    context.output.send(Value::from(
        resolve_external_command(&command)?
            .ok_or_else(|| format!("Could not find the command `{}` on your path", &command))?,
    ))
}

static CONTROL_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "if" => Entry::Value(|| Ok(Value::Command(r#if::If::create_command()))),
    "match" => Entry::Value(|| Ok(Value::Command(r#match::Match::create_command()))),
    "try" => Entry::Value(|| Ok(Value::Command(r#try::Try::create_command()))),
    "while" => Entry::Value(|| Ok(Value::Command(r#while::While::create_command()))),
    "loop" => Entry::Value(|| Ok(Value::Command(r#loop::Loop::create_command()))),
    "for" => Entry::Value(|| Ok(Value::Command(r#for::For::create_command()))),
    "cmd" => Entry::Value(|| Ok(Value::Command(cmd::Cmd::create_command()))),
    "break" => Entry::Value(|| Ok(Value::Command(Break::create_command()))),
    "return" => Entry::Value(|| Ok(Value::Command(Return::create_command()))),
    "timeit" => Entry::Value(|| Ok(Value::Command(timeit::TimeIt::create_command()))),
    "timer" => Entry::Value(|| Ok(Value::Command(timer::Timer::create_command()))),
    "schedule" => Entry::Value(|| Ok(Value::Command(schedule::Schedule::create_command()))),
    "continue" => Entry::Value(|| Ok(Value::Command(Continue::create_command()))),
    "assert" => Entry::Value(|| Ok(Value::Command(Assert::create_command()))),
    "throw" => Entry::Value(|| Ok(Value::Command(Throw::create_command()))),
    "sleep" => Entry::Value(|| Ok(Value::Command(Sleep::create_command()))),
    "timeout" => Entry::Value(|| Ok(Value::Command(Timeout::create_command()))),
    "bg" => Entry::Value(|| Ok(Value::Command(Bg::create_command()))),
    "fg" => Entry::Value(|| Ok(Value::Command(Fg::create_command()))),
    "jobs" => Entry::Value(|| Ok(Value::Command(Jobs::create_command()))),
    "commands" => Entry::Value(|| Ok(Value::Command(Commands::create_command()))),
    "terminate" => Entry::Value(|| Ok(Value::Command(Terminate::create_command()))),
    "pause" => Entry::Value(|| Ok(Value::Command(Pause::create_command()))),
    "resume" => Entry::Value(|| Ok(Value::Command(Resume::create_command()))),
    "exit" => Entry::Value(|| Ok(Value::Command(Exit::create_command()))),
    "help" => Entry::Value(|| Ok(Value::Command(help::HelpSignature::create_command()))),
    "source" => Entry::Value(|| Ok(Value::Command(Source::create_command()))),
    "eval" => Entry::Value(|| Ok(Value::Command(Eval::create_command()))),
    "which" => Entry::Value(|| Ok(Value::Command(Which::create_command()))),
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    let e = root.create_lazy_namespace(
        "control",
        "Commands to control crush behavior.",
        Some(
            "The language's control-flow and process-execution builtins: conditionals and
loops (`if`, `match`, `while`, `loop`, `for`, `break`, and `continue`), error handling
(`try`, `throw`), job control (`bg`, `fg`, `sleep`, `timeout`, `pause`, `terminate`),
running external commands (`cmd`), and script-level utilities like `source`, `which`,
`jobs`, `exit`, and `help` itself.

Imported into the global scope, so e.g. `$control.if` and bare `if` are the same command.
In practice everything here is almost always written bare, since these are
effectively the language's own keywords."
                .into(),
        ),
        &CONTROL_COMMANDS,
    )?;
    root.r#use(&e);
    Ok(())
}
