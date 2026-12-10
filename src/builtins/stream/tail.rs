use crate::lang::command::OutputType::Passthrough;
use crate::lang::data::table::Row;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::state::contexts::CommandContext;
use signature::signature;
use std::collections::VecDeque;

#[signature(
    stream.tail,
    can_block = true,
    needs_scope = false,
    output = Passthrough,
    short = "Return the last row(s) of the input.",
)]
pub struct Tail {
    #[description("the number of rows to return.")]
    #[default(10)]
    rows: i128,
}

fn tail(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Tail::parse(context.remove_arguments(), &context.global_state.printer())?;
    // Not `cfg.rows as usize`: for a negative `rows`, that silently wraps to a huge
    // value, so `q.len() >= cfg.rows as usize` never trips -- the whole point of this
    // command (keeping only the last few rows) silently stops happening, and the
    // queue instead grows to buffer the *entire* input stream in memory.
    let rows = match usize::try_from(cfg.rows) {
        Ok(rows) => rows,
        Err(_) => return command_error("The number of rows can't be negative."),
    };
    let mut input = context.input_stream()?;
    let output = context.initialize_output(input.types())?;
    let mut q: VecDeque<Row> = VecDeque::new();
    while let Some(row) = input.next_row()? {
        if q.len() >= rows {
            q.pop_front();
        }
        q.push_back(row);
    }
    for row in q {
        output.send(row)?;
    }
    Ok(())
}
