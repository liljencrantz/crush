use crate::lang::any_str::AnyStr;
use crate::lang::any_sequence::AnySequence;
use crate::lang::command::Command;
use crate::lang::command::OutputType::{Known, Unknown};
use crate::lang::command::TypeMap;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::state::argument_vector::ArgumentVector;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::this::This;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use chrono::Duration;
use ordered_map::OrderedMap;
use signature::signature;
use std::sync::OnceLock;

/// Builds this command's full dotted path as a zero-allocation `AnySequence<AnyStr>`:
/// a `static` array of `AnyStr::Borrowed` (no `ArcStr`/`Vec` allocation, ever), borrowed
/// for `'static`. A `macro_rules!`, not a function, because each invocation needs its own
/// `static` item sized for its own literal -- a function parameter can't do that.
macro_rules! full {
    ($name:expr) => {{
        static PATH: [AnyStr; 4] = [
            AnyStr::Borrowed("global"),
            AnyStr::Borrowed("types"),
            AnyStr::Borrowed("duration"),
            AnyStr::Borrowed($name),
        ];
        AnySequence::Borrowed(&PATH)
    }};
}

pub fn methods() -> &'static OrderedMap<AnyStr, Command> {
    static CELL: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut res: OrderedMap<AnyStr, Command> = OrderedMap::new();

        res.declare(
            full!("__add__"),
            add,
            false,
            "duration + ($delta.duration | $time.time)",
            "Add the specified delta or time to this duration.",
            None::<&str>,
            Unknown,
            AnySequence::Borrowed(&[]),
            None,
        );
        res.declare(
            full!("__sub__"),
            sub,
            false,
            "duration - $delta.duration",
            "Remove the specified delta from this duration.",
            None::<&str>,
            Known(ValueType::Duration),
            AnySequence::Borrowed(&[]),
            None,
        );
        res.declare(
            full!("__mul__"),
            mul,
            false,
            "duration * $factor.integer",
            "Multiply this duration by the specified factor.",
            None::<&str>,
            Known(ValueType::Duration),
            AnySequence::Borrowed(&[]),
            None,
        );
        res.declare(
            full!("__div__"),
            div,
            false,
            "duration / $divisor.integer",
            "Divide this duration by the specified divisor.",
            None::<&str>,
            Known(ValueType::Duration),
            AnySequence::Borrowed(&[]),
            None,
        );
        Of::declare_method(&mut res);
        Milliseconds::declare_method(&mut res);
        Seconds::declare_method(&mut res);
        Minutes::declare_method(&mut res);
        Hours::declare_method(&mut res);
        Days::declare_method(&mut res);
        NanosecondsPart::declare_method(&mut res);
        Neg::declare_method(&mut res);

        res
    })
}

// Not implemented via binary_op! like the other builtins that still use it below:
// chrono::Duration's (TimeDelta's) own Add/Sub/Mul/Div -- and DateTime's Add --
// each panic internally on overflow. They're thin wrappers around their own
// checked_add/checked_sub/checked_mul/checked_div, immediately followed by an
// unconditional `.expect(...)` (see chrono's own time_delta.rs/datetime/mod.rs) --
// and binary_op!'s $operation is a plain closure with no room to return an error
// instead of a value. Checked explicitly here so overflow (and, for div, a zero
// divisor) become a normal, catchable error instead of a panic that kills the
// calling thread -- confirmed directly: `(1h / 0)` and a sufficiently large
// duration literal multiplied by a large factor both panicked before this fix,
// the first in the main thread, the second in a thread pool worker.
fn add(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(1)?;
    let this = context.this.duration()?;
    match context.arguments.value(0)? {
        Value::Duration(v) => match this.checked_add(&v) {
            Some(res) => context.output.send(Value::Duration(res)),
            None => command_error("Duration overflow"),
        },
        Value::Time(v) => match v.checked_add_signed(this) {
            Some(res) => context.output.send(Value::Time(res)),
            None => command_error("Duration overflow"),
        },
        other => command_error(format!(
            "Incompatible argument type `{}` for arithmetic operation.",
            other.value_type()
        )),
    }
}

// See add above for why this isn't binary_op!.
fn sub(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(1)?;
    let this = context.this.duration()?;
    match context.arguments.value(0)? {
        Value::Duration(v) => match this.checked_sub(&v) {
            Some(res) => context.output.send(Value::Duration(res)),
            None => command_error("Duration overflow"),
        },
        other => command_error(format!(
            "Incompatible argument type `{}` for arithmetic operation.",
            other.value_type()
        )),
    }
}

// See add above for why this isn't binary_op!. Also guards the factor itself: the
// old `b as i32` cast silently wrapped an out-of-i32-range `Value::Integer` (an
// i128) into some unrelated i32 instead of rejecting it, multiplying by the wrong
// number rather than erroring.
fn mul(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(1)?;
    let this = context.this.duration()?;
    match context.arguments.value(0)? {
        Value::Integer(v) => {
            let factor = match i32::try_from(v) {
                Ok(factor) => factor,
                Err(_) => return command_error("Factor is too large."),
            };
            match this.checked_mul(factor) {
                Some(res) => context.output.send(Value::Duration(res)),
                None => command_error("Duration overflow"),
            }
        }
        other => command_error(format!(
            "Incompatible argument type `{}` for arithmetic operation.",
            other.value_type()
        )),
    }
}

// See add above for why this isn't binary_op!. Same out-of-range-factor guard as
// mul above, plus the division-by-zero check `checked_div` alone can't distinguish
// from a genuine overflow -- an explicit check gives a clearer error for the far
// more likely cause.
fn div(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(1)?;
    let this = context.this.duration()?;
    match context.arguments.value(0)? {
        Value::Integer(v) => {
            let divisor = match i32::try_from(v) {
                Ok(divisor) => divisor,
                Err(_) => return command_error("Divisor is too large."),
            };
            if divisor == 0 {
                return command_error("Division by zero");
            }
            match this.checked_div(divisor) {
                Some(res) => context.output.send(Value::Duration(res)),
                None => command_error("Duration overflow"),
            }
        }
        other => command_error(format!(
            "Incompatible argument type `{}` for arithmetic operation.",
            other.value_type()
        )),
    }
}

#[signature(
    types.duration.of,
    can_block = false,
    output = Known(ValueType::Duration),
    short = "Create a new duration.",
    long = "Durations are stored as a time span in number of seconds. Because of leap seconds and daylight saving time, adding for example exactly one day to a `time` value will not always do what you might think, if a leap second or a daylight savings time changeover happened in the interim. The most common way to create a duration is to use a duration literal, such as `1s` for 1 second or `5m` for five minutes. But the `$duration.of` command offers more flexibility.",
    example = "$duration.of minutes=1 seconds=10",
)]
struct Of {
    #[description("the number of nanoseconds in the duration.")]
    #[default(0)]
    nanoseconds: i64,
    #[description("the number of microseconds in the duration.")]
    #[default(0)]
    microseconds: i64,
    #[description("the number of milliseconds in the duration.")]
    #[default(0)]
    milliseconds: i64,
    #[description("the number of seconds in the duration.")]
    #[default(0)]
    seconds: i64,
    #[description("the number of minutes in the duration.")]
    #[default(0)]
    minutes: i64,
    #[description("the number of hours in the duration.")]
    #[default(0)]
    hours: i64,
    #[description(
        "the number of days in the duration. This is internally represented as the number of seconds in a standard day."
    )]
    #[default(0)]
    days: i64,
}

// `try_milliseconds`/`try_seconds`/`try_minutes`/`try_hours`/`try_days`, not the
// plain constructors (which panic on overflow -- see parse_duration_literal's own
// comment on exactly this, above), and `checked_add` to combine them, not a plain
// `+` chain (TimeDelta's own Add panics on overflow too). A sufficiently large
// single field, or a combination of fields that individually fit but whose sum
// doesn't, both used to panic (killing the calling thread) instead of erroring.
fn of(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Of = Of::parse(context.remove_arguments(), &context.global_state.printer())?;

    fn require(d: Option<Duration>) -> CrushResult<Duration> {
        match d {
            Some(d) => Ok(d),
            None => command_error("Duration overflow"),
        }
    }

    let nanoseconds = Duration::nanoseconds(cfg.nanoseconds); // never overflows
    let microseconds = Duration::microseconds(cfg.microseconds); // never overflows
    let milliseconds = require(Duration::try_milliseconds(cfg.milliseconds))?;
    let seconds = require(Duration::try_seconds(cfg.seconds))?;
    let minutes = require(Duration::try_minutes(cfg.minutes))?;
    let hours = require(Duration::try_hours(cfg.hours))?;
    let days = require(Duration::try_days(cfg.days))?;

    let res = require(nanoseconds.checked_add(&microseconds))?;
    let res = require(res.checked_add(&milliseconds))?;
    let res = require(res.checked_add(&seconds))?;
    let res = require(res.checked_add(&minutes))?;
    let res = require(res.checked_add(&hours))?;
    let res = require(res.checked_add(&days))?;
    context.output.send(Value::Duration(res))
}

#[signature(
    types.duration.seconds,
    can_block = false,
    output = Known(ValueType::Integer),
    short = "Returns the number of seconds in this duration, rounded towards zero.",
)]
struct Seconds {}

fn seconds(mut context: CommandContext) -> CrushResult<()> {
    Seconds::parse(context.remove_arguments(), &context.global_state.printer())?;
    let this = context.this.duration()?;
    context
        .output
        .send(Value::Integer(this.num_seconds() as i128))
}

#[signature(
    types.duration.minutes,
    can_block = false,
    output = Known(ValueType::Integer),
    short = "Returns the number of minutes in this duration, rounded towards zero.",
)]
struct Minutes {}

fn minutes(mut context: CommandContext) -> CrushResult<()> {
    Minutes::parse(context.remove_arguments(), &context.global_state.printer())?;
    let this = context.this.duration()?;
    context
        .output
        .send(Value::Integer((this.num_seconds() / 60) as i128))
}

#[signature(
    types.duration.hours,
    can_block = false,
    output = Known(ValueType::Integer),
    short = "Returns the number of hours in this duration, rounded towards zero.",
)]
struct Hours {}

fn hours(mut context: CommandContext) -> CrushResult<()> {
    Hours::parse(context.remove_arguments(), &context.global_state.printer())?;
    let this = context.this.duration()?;
    context
        .output
        .send(Value::Integer((this.num_seconds() / (60 * 60)) as i128))
}

#[signature(
    types.duration.days,
    can_block = false,
    output = Known(ValueType::Integer),
    short = "Returns the number of days in this duration, rounded towards zero.",
)]
struct Days {}

fn days(mut context: CommandContext) -> CrushResult<()> {
    Days::parse(context.remove_arguments(), &context.global_state.printer())?;
    let this = context.this.duration()?;
    context.output.send(Value::Integer(
        (this.num_seconds() / (60 * 60 * 24)) as i128,
    ))
}

#[signature(
    types.duration.milliseconds,
    can_block = false,
    output = Known(ValueType::Integer),
    short = "Returns the number of milliseconds in this duration, rounded towards zero.",
)]
struct Milliseconds {}

fn milliseconds(mut context: CommandContext) -> CrushResult<()> {
    Days::parse(context.remove_arguments(), &context.global_state.printer())?;
    let this = context.this.duration()?;
    context
        .output
        .send(Value::Integer(this.num_milliseconds() as i128))
}

#[signature(
    types.duration.nanoseconds_part,
    can_block = false,
    output = Known(ValueType::Integer),
    short = "Returns the nanosecond part of this duration.",
)]
struct NanosecondsPart {}

fn nanoseconds_part(mut context: CommandContext) -> CrushResult<()> {
    Days::parse(context.remove_arguments(), &context.global_state.printer())?;
    let this = context.this.duration()?;
    context
        .output
        .send(Value::Integer(this.subsec_nanos() as i128))
}

#[signature(
    types.duration.__neg__,
    can_block = false,
    output = Known(ValueType::Duration),
    short = "Negate this duration.",
)]
struct Neg {}

fn __neg__(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context
        .output
        .send(Value::Duration(-context.this.duration()?))
}
