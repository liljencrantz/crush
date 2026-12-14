use crate::data::table::{ColumnType, Row};
use crate::lang::command::OutputType::Known;
use crate::lang::errors::CrushResult;
use crate::lang::signature::number::Number;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use signature::signature;

#[signature(
    random.float,
    can_block = false,
    short = "Generate a random floating point number between 0 (inclusive) and 1 (exclusive).",
    output = Known(ValueType::Float),
)]
struct Float {
    #[default(Number::Float(1.0))]
    #[description("upper bound (exclusive).")]
    to: Number,
}

fn float(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Float = Float::parse(context.remove_arguments(), &context.global_state.printer())?;
    context
        .output
        .send(Value::Float(rand::random::<f64>() * cfg.to.as_float()))?;
    Ok(())
}

static FLOAT_STREAM_OUTPUT_TYPE: [ColumnType; 1] = [ColumnType::new("value", ValueType::Float, "a random floating point number.")];

static INTEGER_STREAM_OUTPUT_TYPE: [ColumnType; 1] = [ColumnType::new("value", ValueType::Integer, "a random integer.")];

#[signature(
    random.float_stream,
    can_block = true,
    needs_scope = false,
    short = "Generate a stream of random floating point numbers between 0 (inclusive) and 1 (exclusive).",
    output = Known(ValueType::table_input_stream(&FLOAT_STREAM_OUTPUT_TYPE)),
    example = "# Generate 20 floating point numbers between 0 and 100",
    example = "$random.float_stream 100 | head 20",
)]
struct FloatStream {
    #[default(Number::Float(1.0))]
    #[description("upper bound (exclusive).")]
    to: Number,
}

fn float_stream(mut context: CommandContext) -> CrushResult<()> {
    let cfg = FloatStream::parse(context.remove_arguments(), &context.global_state.printer())?;
    let to = cfg.to.as_float();
    let output = context.initialize_output(&FLOAT_STREAM_OUTPUT_TYPE)?;
    loop {
        output.send(Row::new(vec![Value::Float(rand::random::<f64>() * to)]))?;
    }
}

#[signature(
    random.integer,
    can_block = false,
    short = "Generate a random integer between 0 and 1 (or some other specified number).",
    output = Known(ValueType::Integer),
)]
struct Integer {
    #[default(2)]
    #[description("upper bound (exclusive).")]
    to: i128,
}

fn integer(mut context: CommandContext) -> CrushResult<()> {
    let cfg = Integer::parse(context.remove_arguments(), &context.global_state.printer())?;
    let n = rand::random::<f64>() * (cfg.to as f64);
    context.output.send(Value::Integer(n as i128))?;
    Ok(())
}

#[signature(
    random.integer_stream,
    can_block = true,
    needs_scope = false,
    short = "Generate a stream of random integer numbers between 0 (inclusive) and 2 (exclusive).",
    output = Known(ValueType::table_input_stream(&INTEGER_STREAM_OUTPUT_TYPE)),
    example = "# Generate 20 integers between 0 and 100",
    example = "$random.integer_stream 100 | head 20",
)]
struct IntegerStream {
    #[default(2)]
    #[description("upper bound (exclusive).")]
    to: i128,
}

fn integer_stream(mut context: CommandContext) -> CrushResult<()> {
    let cfg = IntegerStream::parse(context.remove_arguments(), &context.global_state.printer())?;
    let output = context.initialize_output(&INTEGER_STREAM_OUTPUT_TYPE)?;
    loop {
        output.send(Row::new(vec![Value::Integer(
            (rand::random::<f64>() * (cfg.to as f64)) as i128,
        )]))?;
    }
}

static RANDOM_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "float" => Entry::Value(|| Ok(Value::Command(Float::create_command()))),
    "float_stream" => Entry::Value(|| Ok(Value::Command(FloatStream::create_command()))),
    "integer" => Entry::Value(|| Ok(Value::Command(Integer::create_command()))),
    "integer_stream" => Entry::Value(|| Ok(Value::Command(IntegerStream::create_command()))),
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    root.create_lazy_namespace(
        "random",
        "Random number generation.",
        Some(
            "Uniformly distributed random values: `float`/`integer` for a single value, or \
             `float_stream`/`integer_stream` for an endless stream of them. Floats are drawn \
             from `[0, 1)`; integers default to `0` or `1` (an exclusive upper bound of `2`) \
             unless a different bound is given."
                .into(),
        ),
        &RANDOM_COMMANDS,
    )?;
    Ok(())
}
