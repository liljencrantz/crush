use super::incompatible_arithmetic_type;
use crate::lang::any_str::AnyStr;
use crate::lang::argument::ValidationArgument;
use crate::lang::command::Command;
use crate::lang::command::OutputType::Known;
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::signature::duration_or_time::DurationOrTime;
use crate::lang::signature::text::Text;
use crate::lang::state::argument_vector::ArgumentVector;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::this::This;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use chrono::{DateTime, Duration, Local};
use ordered_map::OrderedMap;
use signature::signature;
use std::sync::OnceLock;

pub fn methods() -> &'static OrderedMap<AnyStr, Command> {
    static CELL: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut res: OrderedMap<AnyStr, Command> = OrderedMap::new();

        Add::declare_method(&mut res);
        Sub::declare_method(&mut res);
        Now::declare_method(&mut res);
        Parse::declare_method(&mut res);
        Format::declare_method(&mut res);
        res
    })
}

#[signature(
    types.time.__add__,
    can_block = false,
    output = Known(ValueType::Time),
    short = "Add the specified delta to this time.",
)]
#[allow(unused)]
struct Add {
    #[description("the number to add.")]
    term: Duration,
}

// Not binary_op!: DateTime's own `+ Duration` panics when the result falls outside
// chrono's representable range, and binary_op!'s operation can't return an error.
fn __add__(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(1)?;
    let this = context.this.time()?;
    match context.arguments.value(0)? {
        Value::Duration(v) => match this.checked_add_signed(v) {
            Some(res) => context.output.send(Value::Time(res)),
            None => command_error("Time overflow"),
        },
        other => incompatible_arithmetic_type(&other),
    }
}

/// `time.__sub__`'s own `dynamic_output`: `Time - Duration` stays a `Time`, `Time - Time`
/// produces a `Duration` -- mirrors `duration::add_dynamic_output`'s shape, swapped.
fn sub_dynamic_output(
    _receiver: Option<crate::lang::argument::ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    match crate::builtins::binary_op::duration_or_time_argument_type(arguments, "term", 0)? {
        Some(ValueType::Duration) => Ok(Known(ValueType::Time)),
        Some(ValueType::Time) => Ok(Known(ValueType::Duration)),
        Some(_) | None => Ok(OutputType::Unknown),
    }
}

#[signature(
    types.time.__sub__,
    can_block = false,
    output = OutputType::Unknown,
    dynamic_output = sub_dynamic_output,
    short = "Remove the specified duration from this time to produce an earlier time, or calculate the difference between two points in time.",
)]
struct Sub {
    #[description("the duration or time to subtract.")]
    term: DurationOrTime,
}

fn __sub__(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Sub = Sub::parse(context.remove_arguments(), &context.global_state.printer())?;
    let this = context.this.time()?;
    match cfg.term {
        // checked, not `-`: DateTime's own `- Duration` panics on an out-of-range result.
        DurationOrTime::Duration(v) => match this.checked_sub_signed(v) {
            Some(res) => context.output.send(Value::Time(res)),
            None => command_error("Time overflow"),
        },
        // Can't overflow: chrono's whole DateTime range spans far less than Duration's.
        DurationOrTime::Time(v) => context.output.send(Value::Duration(this - v)),
    }
}

#[signature(
    types.time.now,
    can_block = false,
    output = Known(ValueType::Time),
    short = "The current point in time.",
    example = "$time.now"
)]
struct Now {}

fn now(context: CommandContext) -> CrushResult<()> {
    context.output.send(Value::Time(Local::now()))
}

#[signature(
    types.time.parse,
    can_block = false,
    output = Known(ValueType::Time),
    short = "Parse a time string using a strptime-style pattern string.",
    long = "After parsing the date, it will be converted to the local time zone.",
    long = "Date specifiers:",
    long = " * `%Y` year with century.",
    long = " * `%y` year without century, zero padded.",
    long = " * `%C` century, zero padded.",
    long = " * `%m` month, zero padded.",
    long = " * `%b` abbreviated month name.",
    long = " * `%h` abbreviated month name.",
    long = " * `%B` full month name.",
    long = " * `%d` day of month, zero padded.",
    long = " * `%e` day of month, space padded.",
    long = " * `%a` weekday as abbreviated name.",
    long = " * `%A` weekday as full name.",
    long = " * `%w` weekday as a number, where 0 is Sunday and 6 is Saturday.",
    long = " * `%u` weekday as a number, where 1 is Monday and 7 is Sunday.",
    long = " * `%U` week number of the year (Sunday as first day of week), zero padded.",
    long = " * `%W` week number of the year (Monday as first day of week), zero padded.",
    long = " * `%G` same to %Y but uses the year number in ISO 8601 week date.",
    long = " * `%g` same to %y but uses the year number in ISO 8601 week date.",
    long = " * `%V` same to %U but uses the year number in ISO 8601 week date.",
    long = " * `%j` day of the year, zero-padded.",
    long = " * `%D` month-day-year format. Same to %m/%d/%y.",
    long = " * `%x` month-day-year format. Same to %m/%d/%y.",
    long = " * `%F` year-month-day format (ISO 8601). Same to %Y-%m-%d.",
    long = " * `%v` day-month-year format. Same to %e-%b-%Y.",
    long = "Time specifiers:",
    long = " * `%H` hour (24-hour clock) as a zero-padded number.",
    long = " * `%k` hour (24-hour clock) as a space-padded number.",
    long = " * `%I` hour (12-hour clock) as a zero-padded number.",
    long = " * `%l` hour (12-hour clock) as a space-padded number.",
    long = " * `%P` locale’s equivalent of either am or pm.",
    long = " * `%p` locale’s equivalent of either AM or PM.",
    long = " * `%M` minute as a zero-padded number.",
    long = " * `%S` second as a zero-padded number.",
    long = " * `%f` fractional nanoseconds since last whole seconds, zero-padded.",
    long = " * `%R` hour-minute format. Same to %H:%M.",
    long = " * `%T` hour-minute-second format. Same to %H:%M:%S.",
    long = " * `%X` hour-minute-second format. Same to %H:%M:%S.",
    long = " * `%r` hour-minute-second format in 12-hour clocks. Same to %I:%M:%S %p.",
    long = "Time zone specifiers:",
    long = " * `%z` UTC offset in the form +HHMM or -HHMM.",
    long = " * `%Z` time zone name.",
    long = " * `%:z` a colon, followed by UTC offset in the form +HHMM or -HHMM.",
    long = "Special characters:",
    long = " * `%c` ctime date & time format. Same to %a %b %e %T %Y sans \\n.",
    long = " * `%+` ISO 8601 / RFC 3339 date & time format.",
    long = " * `%s` UNIX timestamp, the number of seconds since 1970-01-01 00:00 UTC.",
    long = " * `%t` a literal tab character.",
    long = " * `%n` a literal newline character.",
    long = " * `%%` a literal % character.",
    example = "$time.parse format=\"%s\" time=\"1234567890\"",
)]
struct Parse {
    #[description("the format of the time.")]
    format: Text,
    #[description("the time string to parse.")]
    time: Text,
}

fn parse(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Parse = Parse::parse(context.remove_arguments(), &context.global_state.printer())?;
    let tm = DateTime::parse_from_str(&cfg.time.as_string()?, &cfg.format.as_string()?)?;
    let dt = tm.with_timezone(&Local);
    context.output.send(Value::Time(dt))
}

#[signature(
    types.time.format,
    can_block = false,
    output = Known(ValueType::String),
    short = "Format this time using a strftime-style pattern string.",
    long = "Date specifiers:",
    long = " * `%Y` year with century.",
    long = " * `%y` year without century, zero padded.",
    long = " * `%C` century, zero padded.",
    long = " * `%m` month, zero padded.",
    long = " * `%b` abbreviated month name.",
    long = " * `%h` abbreviated month name.",
    long = " * `%B` full month name.",
    long = " * `%d` day of month, zero padded.",
    long = " * `%e` day of month, space padded.",
    long = " * `%a` weekday as abbreviated name.",
    long = " * `%A` weekday as full name.",
    long = " * `%w` weekday as a number, where 0 is Sunday and 6 is Saturday.",
    long = " * `%u` weekday as a number, where 1 is Monday and 7 is Sunday.",
    long = " * `%U` week number of the year (Sunday as first day of week), zero padded.",
    long = " * `%W` week number of the year (Monday as first day of week), zero padded.",
    long = " * `%G` same to %Y but uses the year number in ISO 8601 week date.",
    long = " * `%g` same to %y but uses the year number in ISO 8601 week date.",
    long = " * `%V` same to %U but uses the year number in ISO 8601 week date.",
    long = " * `%j` day of the year, zero-padded.",
    long = " * `%D` month-day-year format. Same to %m/%d/%y.",
    long = " * `%x` month-day-year format. Same to %m/%d/%y.",
    long = " * `%F` year-month-day format (ISO 8601). Same to %Y-%m-%d.",
    long = " * `%v` day-month-year format. Same to %e-%b-%Y.",
    long = "Time specifiers:",
    long = " * `%H` hour (24-hour clock) as a zero-padded number.",
    long = " * `%k` hour (24-hour clock) as a space-padded number.",
    long = " * `%I` hour (12-hour clock) as a zero-padded number.",
    long = " * `%l` hour (12-hour clock) as a space-padded number.",
    long = " * `%P` locale’s equivalent of either am or pm.",
    long = " * `%p` locale’s equivalent of either AM or PM.",
    long = " * `%M` minute as a zero-padded number.",
    long = " * `%S` second as a zero-padded number.",
    long = " * `%f` fractional nanoseconds since last whole seconds, zero-padded.",
    long = " * `%R` hour-minute format. Same to %H:%M.",
    long = " * `%T` hour-minute-second format. Same to %H:%M:%S.",
    long = " * `%X` hour-minute-second format. Same to %H:%M:%S.",
    long = " * `%r` hour-minute-second format in 12-hour clocks. Same to %I:%M:%S %p.",
    long = "Time zone specifiers:",
    long = " * `%z` UTC offset in the form +HHMM or -HHMM.",
    long = " * `%Z` time zone name.",
    long = " * `%:z` a colon, followed by UTC offset in the form +HHMM or -HHMM.",
    long = "Special characters:",
    long = " * `%c` ctime date & time format. Same to %a %b %e %T %Y sans \\n.",
    long = " * `%+` ISO 8601 / RFC 3339 date & time format.",
    long = " * `%s` UNIX timestamp, the number of seconds since 1970-01-01 00:00 UTC.",
    long = " * `%t` a literal tab character.",
    long = " * `%n` a literal newline character.",
    long = " * `%%` a literal % character.",
    example = "$time.now.format \"%s\"",
)]
struct Format {
    #[description("the format of the time.")]
    format: Text,
}

fn format(mut context: CommandContext) -> CrushResult<()> {
    let time = context.this.time()?;
    let cfg: Format = Format::parse(context.remove_arguments(), &context.global_state.printer())?;
    context
        .output
        .send(Value::from(time.format(&cfg.format.as_string()?).to_string()))
}
