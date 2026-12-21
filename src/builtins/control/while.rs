use crate::lang::command::Command;
use crate::lang::command::OutputType::Known;
use crate::lang::errors::{CrushResult, data_error, terminate};
use crate::lang::pipe::pipe;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::ScopeType::Loop;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use signature::signature;

#[signature(
    control.r#while,
    condition = true,
    output = Known(ValueType::Empty),
    short = "Repeatedly execute the body for as long the condition is met.",
    long = "The loop body is optional. If not specified, the condition is executed until it returns false. This effectively means that the condition becomes the body, and the loop break check comes at the end of the loop.",
    example = "while {$path.exists ./some_file} {echo \"hello\"}",
    example = "# while is real grammar in expression mode too -- the condition is a bare",
    example = "# expression there, not wrapped in its own {...} block like in command mode",
    example = "assert ((",
    example = "    $i := 0",
    example = "    $sum := 0",
    example = "    while $i < 5 {",
    example = "        $sum = ($sum + $i)",
    example = "        $i = ($i + 1)",
    example = "    }",
    example = "    $sum",
    example = ") == 10)",
)]
pub struct While {
    #[description("the condition.")]
    condition: Command,

    #[description("the command to invoke as long as the condition is true.")]
    body: Option<Command>,
}

fn r#while(mut context: CommandContext) -> CrushResult<()> {
    let cfg: While = While::parse(context.remove_arguments(), &context.global_state.printer())?;

    loop {
        // Checked once per iteration, directly on the enclosing job's own flag: a loop
        // whose condition/body are pure builtins (`while {$true} {}`) never reaches any
        // other termination checkpoint (no external process, no controlled stream send,
        // and a one-statement closure body skips the closure's own between-statements
        // check), so without this, `terminate` could never stop it. It used to *look*
        // stoppable only by accident: once the script's own scope was torn down at exit,
        // the next dynamic lookup of `$true` failed and errored the loop out -- which
        // the static validation pass's permanent early-binding of `$true` (see
        // `ValueDefinition::Bound`) rightly removes, turning that into a real hang at
        // exit. Checks the enclosing jobs too (see
        // `termination_requested_including_ancestors`), since the loop's own nested job
        // may have been created after `terminate` already ran. The flag stays true once
        // set (see `JobHandle::termination_requested`), so a later `resume` doesn't
        // un-terminate the loop either.
        if context
            .global_state
            .termination_requested_including_ancestors(&context.command_handle().job_handle)
        {
            return terminate();
        }
        let (sender, receiver) = pipe();

        let cond_env = context.scope.create_child(&context.scope, Loop);
        cfg.condition.eval(
            context
                .empty()
                .with_scope(cond_env.clone())
                .with_output(sender),
        )?;
        if cond_env.is_stopped() {
            break;
        }

        match receiver.recv()? {
            Value::Bool(true) => match &cfg.body {
                Some(body) => {
                    let body_env = context.scope.create_child(&context.scope, Loop);
                    body.eval(context.empty().with_scope(body_env.clone()))?;
                    if body_env.is_stopped() {
                        break;
                    }
                }
                None => {}
            },
            Value::Bool(false) => break,
            v => {
                return data_error(format!(
                    "Loop condition must output value of boolean type, got a value of type {}",
                    v.value_type().brief()
                ));
            }
        }
    }
    context.output.empty()
}
