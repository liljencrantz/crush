use crate::lang::command::Command;
use crate::lang::command::OutputType::Known;
use crate::lang::errors::{CrushResult, terminate};
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::ScopeType;
use crate::lang::value::ValueType;
use signature::signature;

#[signature(
    control.r#loop,
    condition = true,
    output = Known(ValueType::Empty),
    short = "Repeatedly execute the body until the break command is called.",
    example = "loop {",
    example = "  if $(i_am_tired) {",
    example = "    break",
    example = "  }",
    example = "  echo Working",
    example = "}",
    example = "# loop is real grammar in expression mode too, with the exact same syntax",
    example = "assert ((",
    example = "    $i := 0",
    example = "    $sum := 0",
    example = "    loop {",
    example = "        if $i >= 5 { break }",
    example = "        $sum = $sum + $i",
    example = "        $i = $i + 1",
    example = "    }",
    example = "    $sum",
    example = ") == 10)",
)]
pub struct Loop {
    #[description("the command to repeatedly invoke.")]
    body: Command,
}

fn r#loop(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Loop = Loop::parse(context.remove_arguments(), &context.global_state.printer())?;
    loop {
        // See `while`'s own identical check (`while.rs`) for why a loop needs to check
        // its enclosing job's termination flag itself, every iteration.
        if context
            .global_state
            .termination_requested_including_ancestors(&context.command_handle().job_handle)
        {
            return terminate();
        }
        let env = context.scope.create_child(&context.scope, ScopeType::Loop);
        cfg.body.eval(context.empty().with_scope(env.clone()))?;
        if env.is_stopped() {
            context.output.empty()?;
            break;
        }
    }
    Ok(())
}
