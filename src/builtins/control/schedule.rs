use crate::data::table::ColumnType;
use crate::lang::command::Command;
use crate::lang::data::table::Row;
use crate::lang::errors::{CrushResult, terminate};
use crate::lang::job_control::{ChannelBasedController, StreamControlMessage};
use crate::lang::pipe::pipe;
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::ValueType;
use chrono::{Duration, Local};
use crossbeam::channel::{Receiver, bounded, select};
use signature::signature;
use std::mem::swap;
use std::sync::Arc;
use crate::util::interruptible_sleep::interruptible_sleep;

#[signature(
    control.schedule,
    short = "Schedule events at specified time intervals.",
    long = "* If a command is specified, timer will run the command at the specified cadence.",
    long = "* If timer is used inside a pipeline, it will read one row of input at the specified cadence and write it out again. This allows you to set the pace of the output of another command.",
    long = "* Otherwise, timer will simply write an empty row at the specified cadence. This empty row can then act as a heartbeat, allowing a downstream command to get woken up at the right interval.",
    long = "",
    long = "If a command fails, the timer will stop.",
    example = "# Show one row of the pipeline output every second",
    example = "files / --recursive | schedule 1s",
    example = "# Wait for a second and then print hello once",
    example = "schedule 1s command={ echo hello } --once",
    example = "# Print Hello to the screen once per second",
    example = "schedule 1s | each {echo Hello}",
)]
pub struct Schedule {
    #[description("the interval between heartbeats. ")]
    interval: Duration,

    #[description(
        "the delay for the first heartbeat. If no initial delay is specified, use the interval parameter."
    )]
    initial_delay: Option<Duration>,

    #[description("a command to run at each heartbeat.")]
    command: Option<Command>,

    #[description(
        "if heart beat delivery starts blocking, catch up by sending more heartbeats afterwards."
    )]
    #[default(false)]
    schedule_at_fixed_rate: bool,

    #[description("only schedule a single heartbeat. After that, exit.")]
    #[default(false)]
    once: bool,
}


fn schedule(mut context: CommandContext) -> CrushResult<()> {
    let mut cfg: Schedule =
        Schedule::parse(context.remove_arguments(), &context.global_state.printer())?;

    let (control_sender, control_receiver) = bounded(1);
    let control = Arc::from(ChannelBasedController::new(control_sender));
    context.command_handle().register(control);

    let initial_delay = if let Some(id) = &cfg.initial_delay {
        *id
    } else {
        cfg.interval
    };

    let mut cmd = None;
    swap(&mut cmd, &mut cfg.command);
    // `initialize_output` -- in every branch below -- sends this command's own output
    // stream *handle* downstream immediately, which must happen before the initial
    // delay, not after: a downstream `can_block = false` command reading from this
    // pipeline (e.g. `echo`, see `PrettyPrinter::print_value`'s own doc comment) blocks
    // *synchronously* receiving that handle, since `PrettyPrinter`'s own
    // thread-per-stream design only covers draining *rows* off a stream it already has
    // in hand -- not waiting for the stream itself to even arrive. Sending it late
    // reintroduces exactly the "a backgrounded job blocks its own dispatching thread"
    // problem this whole architecture exists to avoid -- confirmed directly:
    // `seq | schedule 2s | echo &`'s own dispatch took ~2s to return control to the
    // next statement, not the "few milliseconds" its own regression test
    // (tests/echo_background_stream_does_not_block.crush) assumed, until this was
    // reordered. The delay itself still has to happen somewhere, so each branch below
    // sleeps immediately after initializing its own output, before producing anything.
    match cmd {
        None => {
            if context.input.is_pipeline() {
                let mut input = context.input_stream()?;
                let output = context.initialize_output(input.types())?;
                interruptible_sleep(&initial_delay, &control_receiver)?;
                run(cfg, &control_receiver, || match input.next_row()? {
                    Some(row) => {
                        output.send(row)?;
                        Ok(true)
                    }
                    None => Ok(false),
                })
            } else {
                let output = context.initialize_output(&[])?;
                interruptible_sleep(&initial_delay, &control_receiver)?;
                run(cfg, &control_receiver, || {
                    output.send(Row::new(vec![]))?;
                    Ok(true)
                })
            }
        }
        Some(cmd) => {
            let output = context.initialize_output(&[ColumnType::new(
                "value",
                ValueType::Any,
                "the output of invoking the command at this heartbeat.",
            )])?;
            interruptible_sleep(&initial_delay, &control_receiver)?;
            let base_context = context.empty();
            let env = context.scope.clone();
            run(cfg, &control_receiver, || {
                // Run this heartbeat's invocation on its own tracked thread rather than
                // calling cmd.eval(...) directly here: that used to block this thread --
                // the same one that otherwise checks `control_receiver` between
                // heartbeats via interruptible_sleep -- for the invocation's entire
                // duration, with no way for pause/terminate to reach it
                // until it finished on its own. Spawning it under context's own
                // CommandHandle (next_command_handle) keeps it under this job's own
                // job_id, so a message sent to this job already reaches it directly --
                // and, if `cmd` is itself a closure, its own body's nested job (see
                // GlobalState::descendant_job_ids) is reachable the same way.
                let (sender, receiver) = pipe();
                let local_cmd = cmd.clone();
                let local_context = base_context
                    .clone()
                    .with_scope(env.clone())
                    .with_output(sender);
                let (done_sender, done_receiver) = bounded(1);
                context.global_state.threads().spawn(
                    "schedule:command",
                    &context.next_command_handle(),
                    move || {
                        let res = local_cmd.eval(local_context);
                        let _ = done_sender.send(res);
                        Ok(())
                    },
                )?;
                wait_for_command(&done_receiver, &control_receiver)?;
                output.send(Row::new(vec![receiver.recv()?]))?;
                Ok(true)
            })
        }
    }
}

/// Blocks until `done` produces the spawned command's result, while still reacting to
/// `control` the same way `interruptible_sleep` does: Pause blocks this thread (not the
/// spawned command's own thread, which keeps running) until Resume or Terminate, and
/// Terminate aborts immediately without waiting for the command to actually finish. This
/// keeps schedule's own loop thread responsive to job control even while the command it
/// dispatched may still be running (or stuck) on its own thread.
fn wait_for_command(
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
                wait_for_command(done, control)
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
                wait_for_command(done, control)
            }
            Err(err) => Err(err.into()),
        },
    }
}

/// Runs `f` on the configured cadence. `f` returns `Ok(true)` to keep going, `Ok(false)`
/// to stop (e.g. the piped input stream is exhausted), or `Err` for a genuine failure,
/// which stops the loop and propagates.
fn run(
    cfg: Schedule,
    control_receiver: &Receiver<StreamControlMessage>,
    mut f: impl FnMut() -> CrushResult<bool>,
) -> CrushResult<()> {
    if cfg.schedule_at_fixed_rate {
        let mut last_time = Local::now();
        loop {
            if !f()? {
                break;
            }
            if cfg.once {
                break;
            }
            last_time = last_time + cfg.interval.clone();
            let next_duration = last_time - Local::now();
            if next_duration > Duration::seconds(0) {
                interruptible_sleep(&next_duration, &control_receiver)?;
            }
        }
    } else {
        loop {
            if !f()? {
                break;
            }
            if cfg.once {
                break;
            }
            interruptible_sleep(&cfg.interval, &control_receiver)?;
        }
    }
    Ok(())
}
