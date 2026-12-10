use crate::lang::command::OutputType::Passthrough;
use crate::lang::data::table::Row;
use crate::lang::errors::CrushResult;
use crate::lang::state::contexts::CommandContext;
use signature::signature;

#[signature(
    stream.reverse,
    can_block = true,
    needs_scope = false,
    short = "Reverses the order of the rows in the input.",
    output = Passthrough)]
pub struct Reverse {}

fn reverse(mut context: CommandContext) -> CrushResult<()> {
    Reverse::parse(
        context.remove_arguments().clone(),
        &context.global_state.printer(),
    )?;
    let mut input = context.input_stream()?;
    let output = context.initialize_output(input.types())?;
    let mut q: Vec<Row> = Vec::new();
    while let Some(row) = input.next_row()? {
        q.push(row);
    }
    while !q.is_empty() {
        output.send(q.pop().unwrap())?;
    }
    Ok(())
}
