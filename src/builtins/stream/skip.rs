use crate::lang::command::OutputType::Passthrough;
use crate::lang::errors::CrushResult;
use crate::lang::state::contexts::CommandContext;
use signature::signature;
#[signature(
    stream.skip,
    can_block = true,
    needs_scope = false,
    output = Passthrough,
    short = "Skip the specified number of rows from the beginning of the stream and return the remainder.",
    long = "If the stream has fewer than the specified number of rows, an empty stream will be returned.",
)]
pub struct Skip {
    #[description("the number of rows to skip.")]
    #[default(1)]
    rows: i128,
}

fn skip(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Skip::parse(context.remove_arguments(), &context.global_state.printer())?;
    let mut input = context.input_stream()?;
    let output = context.initialize_output(input.types())?;
    let mut res: i128 = 0;
    while res < cfg.rows {
        if input.next_row()?.is_none() {
            return Ok(());
        }
        res += 1;
    }
    while let Some(row) = input.next_row()? {
        output.send(row)?;
    }
    Ok(())
}
