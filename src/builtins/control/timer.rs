use crate::builtins::control::timeit::time_run;
use crate::lang::command::Command;
use crate::lang::command::OutputType::Known;
use crate::lang::errors::CrushResult;
use crate::lang::job_control::ChannelBasedController;
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::{Value, ValueType};
use crossbeam::channel::bounded;
use signature::signature;
use std::sync::Arc;

#[signature(
    control.timer,
    output = Known(ValueType::Duration),
    short = "Execute a command once and return the execution time.",
    long = "The command's own output is discarded by default, the same way and for",
    long = "the same reason `timeit`'s own is -- pass `--verbose` to print it instead.",
    example = "timer {files|sort size}",
)]
pub struct Timer {
    #[description("the command to time.")]
    it: Command,

    #[description("print the command's own output instead of silently discarding it.")]
    #[default(false)]
    verbose: bool,
}

fn timer(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Timer = Timer::parse(context.remove_arguments(), &context.global_state.printer())?;
    let (control_sender, control_receiver) = bounded(1);
    let control = Arc::from(ChannelBasedController::new(control_sender));
    context.command_handle().register(control);
    context.output.send(Value::Duration(time_run(
        &cfg.it,
        &context,
        &control_receiver,
        cfg.verbose,
    )?))
}
