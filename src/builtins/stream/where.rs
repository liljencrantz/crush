use super::predicate::evaluate;
use crate::lang::command::Command;
use crate::lang::command::OutputType::Passthrough;
use crate::lang::errors::CrushResult;
use crate::lang::state::contexts::CommandContext;
use signature::signature;

#[signature(
    stream.r#where,
    can_block = true,
    output = Passthrough,
    short = "Filter out rows from input based on condition.",
    long = "The columns of the row are exported to the environment using the column names, i.e. if the table the `where` command is applied to has columns `a` and `b`, then the environment will have variables `type` and `name`, the variables `$type` and `$name` will be set to the values of the columns in the current row on each execution of the closure.",
    example = "# List all subdirectories to the current working directory",
    example = "files | where {($type == \"directory\")}")]
pub struct Where {
    #[description("the condition to filter on.")]
    condition: Command,
}

pub fn r#where(mut context: CommandContext) -> CrushResult<()> {
    let source = context.arguments[0].source.clone();
    let cfg = Where::parse(context.remove_arguments(), &context.global_state.printer())?;

    let mut input = context.input_stream()?;
    let base_context = context.empty();

    let output = context.initialize_output(input.types())?;
    while let Some(row) = input.next_row()? {
        match evaluate(&cfg.condition, &source, &row, input.types(), &base_context) {
            Ok(val) => {
                if val && output.send(row).is_err() {
                    break;
                }
            }
            Err(e) => base_context.global_state.warn(&e),
        }
    }
    Ok(())
}
