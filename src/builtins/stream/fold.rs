use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::ast::source::Source;
use crate::lang::command::Command;
use crate::lang::command::OutputType;
use crate::lang::command::OutputType::Unknown;
use crate::lang::command::PipeInputType;
use crate::lang::errors::CrushResult;
use crate::lang::pipe::pipe;
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::ValueType;
use crate::lang::{argument::Argument, data::table::ColumnType};
use crate::lang::{data::table::Row, value::Value};
use signature::signature;

/// `fold`'s own `dynamic_output`: `body` is called once per row with the row's own
/// columns plus `acc` as named arguments (see `accumulate` below), so its own output
/// type -- which becomes `fold`'s own output, once the input is exhausted -- is
/// `body.output_type(...)` called against the real input columns with a synthetic
/// extra `acc` column (typed from `initial`'s own type) appended. Requires no changes
/// to `Closure`/`column_seeds`/the trait itself: `column_seeds` already treats every
/// column in whatever schema it's handed uniformly, so a column that isn't a *real*
/// input column works exactly the same way a real one would.
///
/// `initial`/`body` are matched by name when named, and otherwise by which one's own
/// value resolves to a `Command` -- not by declaration order (`initial` first, `body`
/// second): `fold`'s own argument binding is type-directed for its unnamed arguments,
/// confirmed directly (`fold {($acc + $value)} initial=0` and `fold 0 {($acc +
/// $value)}` both bind identically), so a position-based `seen_unnamed` counter like
/// `if`/`try`'s own would mis-assign `body`'s own closure literal to `initial`
/// whenever it's written first, the common, example-documented order.
fn fold_dynamic_output(
    _receiver: Option<ArgumentValue>,
    input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let input_columns: &[ColumnType] = match &input {
        PipeInputType::Known(
            ValueType::TableInputStream(c) | ValueType::TableOutputStream(c) | ValueType::Table(c),
        ) => c,
        _ => return Ok(Unknown),
    };

    let mut initial_type: Option<ValueType> = None;
    let mut body: Option<&Command> = None;
    let mut unnamed: Vec<&ValidationArgument> = Vec::new();

    for arg in arguments {
        match &arg.argument_type {
            Some(name) if name == "initial" => {
                initial_type = match &arg.value {
                    ArgumentValue::Value(v) => Some(v.value_type()),
                    ArgumentValue::Type(t) => Some(t.clone()),
                    ArgumentValue::Unknown => None,
                };
            }
            Some(name) if name == "body" => {
                if let ArgumentValue::Value(Value::Command(cmd)) = &arg.value {
                    body = Some(cmd);
                }
            }
            Some(_) => {}
            None => unnamed.push(arg),
        }
    }

    for arg in unnamed {
        match &arg.value {
            ArgumentValue::Value(Value::Command(cmd)) if body.is_none() => {
                body = Some(cmd);
            }
            ArgumentValue::Value(v) if initial_type.is_none() => {
                initial_type = Some(v.value_type());
            }
            ArgumentValue::Type(t) if initial_type.is_none() => {
                initial_type = Some(t.clone());
            }
            _ => {}
        }
    }

    let (Some(initial_type), Some(body)) = (initial_type, body) else {
        return Ok(Unknown);
    };

    let mut row_columns = input_columns.to_vec();
    row_columns.push(ColumnType::new(
        "acc",
        initial_type,
        "the accumulator's value before this row.",
    ));

    Ok(
        match body.output_type(&OutputType::Known(ValueType::TableInputStream(row_columns))) {
            Some(t) => OutputType::Known(t),
            None => Unknown,
        },
    )
}

#[signature(
    stream.fold,
    can_block = true,
    output = Unknown,
    dynamic_output = fold_dynamic_output,
    short = "Accumulate a single result across all rows of input using a user-supplied closure.",
    long = "`body` is called once per input row, with the accumulator available as `acc`",
    long = "and the row's own columns exported by name, exactly like `where`/`each`. Its",
    long = "return value becomes the accumulator for the next row; once the input is",
    long = "exhausted, the final accumulator is fold's own output. This is the general",
    long = "escape hatch for one-off aggregations that don't have (or don't need) their own",
    long = "dedicated command like `sum` or `max`.",
    example = "# Sum 1 through 5 by hand",
    example = "seq 1 6 | fold {($acc + $value)} initial=0",
    example = "# Build a comma separated string from a column",
    example = "files | fold {(\"{}, {}\".format($acc, $file))} initial=\"\"",
)]
pub struct Fold {
    #[description("the accumulator's value before the first row is processed.")]
    initial: Value,
    #[description(
        "called once per row with the accumulator (`acc`) and the row's own columns as named arguments; its return value is the next accumulator."
    )]
    body: Command,
}

fn accumulate(
    body: Command,
    source: &Source,
    acc: Value,
    row: &Row,
    input_type: &[ColumnType],
    base_context: &CommandContext,
) -> CrushResult<Value> {
    let mut arguments: Vec<Argument> = Vec::from(row.clone())
        .drain(..)
        .zip(input_type.iter())
        .map(|(c, t)| Argument::named(t.name(), c, source))
        .collect();
    arguments.push(Argument::named("acc", acc, source));

    let (sender, receiver) = pipe();

    body.eval(
        base_context
            .clone()
            .with_args(arguments, None)
            .with_output(sender),
    )?;

    receiver.recv()
}

fn fold(mut context: CommandContext) -> CrushResult<()> {
    let source = context.arguments[0].source.clone();
    let cfg = Fold::parse(context.remove_arguments(), &context.global_state.printer())?;

    let mut input = context.input_stream()?;
    let base_context = context.empty();

    let mut acc = cfg.initial;
    while let Some(row) = input.next_row()? {
        acc = accumulate(
            cfg.body.clone(),
            &source,
            acc,
            &row,
            input.types(),
            &base_context,
        )?;
    }
    context.output.send(acc)
}
