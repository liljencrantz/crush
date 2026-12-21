use crate::lang::any_str::AnyStr;
use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::Command;
use crate::lang::command::OutputType::Known;
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::signature::text::Text;
use crate::lang::state::argument_vector::ArgumentVector;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::this::This;
use crate::lang::value::Value;
use crate::lang::{data::list::List, value::ValueType};
use ordered_map::OrderedMap;
use signature::signature;
use std::sync::OnceLock;

mod format;

pub fn methods() -> &'static OrderedMap<AnyStr, Command> {
    static CELL: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut res: OrderedMap<AnyStr, Command> = OrderedMap::new();

        Lower::declare_method(&mut res);
        Upper::declare_method(&mut res);
        Repeat::declare_method(&mut res);
        Split::declare_method(&mut res);
        Trim::declare_method(&mut res);
        format::Format::declare_method(&mut res);
        Join::declare_method(&mut res);
        LPad::declare_method(&mut res);
        RPad::declare_method(&mut res);
        StartsWith::declare_method(&mut res);
        EndsWith::declare_method(&mut res);
        IsAlphanumeric::declare_method(&mut res);
        IsAlphabetic::declare_method(&mut res);
        IsAscii::declare_method(&mut res);
        IsLowercase::declare_method(&mut res);
        IsUppercase::declare_method(&mut res);
        IsWhitespace::declare_method(&mut res);
        IsControl::declare_method(&mut res);
        Len::declare_method(&mut res);
        Bytes::declare_method(&mut res);
        IsDigit::declare_method(&mut res);
        Substr::declare_method(&mut res);
        GetItem::declare_method(&mut res);
        Is::declare_method(&mut res);
        IsNot::declare_method(&mut res);

        res
    })
}

#[signature(
    types.string.len,
    can_block = false,
    output = Known(ValueType::Integer),
    short = "Returns the length (in number of unicode characters) of the string.",
    long = "Note that a unicode character is not always what a human would consider a character, and there are often different ways to generate identical looking strings with different numbers of characters, as in the example below.",
    example = "# Returns 1",
    example = "\"é\".len",
    example = "# Returns 2",
    example = "\"é\".len",
)]
struct Len {}

fn len(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context.output.send(Value::Integer(
        context.this.string()?.chars().count() as i128
    ))
}

#[signature(
    types.string.bytes,
    can_block = false,
    output = Known(ValueType::Integer),
    short = "Returns the length (in number of bytes) of the string, as encoded using UTF-8.",
    long = "A raw byte (`\\yXX`) counts as the one byte it stands for.",
    long = "",
    long = "Note that there are often different ways to generate identical looking strings of different lengths, as in the example below.",
    example = "# Returns 2",
    example = "\"é\".bytes",
    example = "# Returns 3",
    example = "\"é\".bytes",
)]
struct Bytes {}

fn bytes(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context
        .output
        .send(Value::Integer(pua_escape::encode(&context.this.string()?).len() as i128))
}

#[signature(
    types.string.upper, can_block = false, output = Known(ValueType::String),
    short = "Returns an identical string but in upper case")]
struct Upper {}

fn upper(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context
        .output
        .send(Value::from(context.this.string()?.to_uppercase()))
}

#[signature(
    types.string.lower, can_block = false, output = Known(ValueType::String),
    short = "Returns an identical string but in lower case")]
struct Lower {}

fn lower(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context
        .output
        .send(Value::from(context.this.string()?.to_lowercase()))
}

#[signature(
    types.string.split,
    can_block = false,
    output = Known(ValueType::list(ValueType::String)),
    short = "Splits a string using the specified separator.",
    example = "# Returns [\"Hello\", \"World\"]",
    example = "\"Hello World\".split \" \"",
)]
struct Split {
    #[description("the separator to split on.")]
    separator: Text,
}

fn split(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Split = Split::parse(context.remove_arguments(), &context.global_state.printer())?;
    let this = context.this.string()?;

    context.output.send(
        List::new(
            ValueType::String,
            this.split(&cfg.separator.as_string()?)
                .map(|s| Value::from(s))
                .collect::<Vec<_>>(),
        )
        .into(),
    )
}

#[signature(
    types.string.trim,
    can_block = false,
    output = Known(ValueType::String),
    short = "Returns a string with all whitespace trimmed from both ends")]
struct Trim {}

fn trim(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(0)?;
    context
        .output
        .send(Value::from(context.this.string()?.trim()))
}

#[signature(
    types.string.join,
    can_block = false,
    output = Known(ValueType::String),
    short = "Join all arguments by the specified string.",
    example = "# Returns \"1, 2, 3, 4\"",
    example = "\", \".join 1 2 3 4",
)]
struct Join {
    #[unnamed()]
    #[description("the elements to join.")]
    elements: Vec<Value>,
}

fn join(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Join = Join::parse(context.remove_arguments(), &context.global_state.printer())?;
    let s = context.this.string()?;
    let mut res = String::new();
    let mut first = true;

    for el in cfg.elements {
        if first {
            first = false;
        } else {
            res.push_str(&s);
        }
        res.push_str(&el.to_string());
    }

    context.output.send(Value::from(res))
}

#[signature(
    types.string.lpad,
    can_block = false,
    output = Known(ValueType::String),
    short = "Returns a string truncated or left-padded to be the exact specified length.",
    example = "# Returns \"     Hello\"",
    example = "\"Hello\".lpad 10",
    example = "# Returns \"He\"",
    example = "\"Hello\".lpad 2",
)]
struct LPad {
    #[description("the length to pad to.")]
    length: i128,
    #[description("the character to pad with.")]
    #[default(" ")]
    padding: Text,
}

fn lpad(mut context: CommandContext) -> CrushResult<()> {
    let cfg: LPad = LPad::parse(context.remove_arguments(), &context.global_state.printer())?;
    let s = context.this.string()?;
    // Not `cfg.length as usize`: for a negative `length`, that silently wraps to a
    // huge positive value instead of erroring, and `padding.repeat(len - char_count)`
    // below then tries to allocate a string of roughly that size -- panicking with
    // "capacity overflow" (confirmed: `"hi".lpad (0 - 5)` kills a pool worker thread
    // this way) rather than rejecting the obviously-invalid negative length cleanly.
    let len = match usize::try_from(cfg.length) {
        Ok(len) => len,
        Err(_) => return command_error("The length can't be negative."),
    };
    let padding = cfg.padding.as_string()?;
    if padding.chars().count() != 1 {
        command_error("Padding string must be exactly one character long.")
    } else {
        let char_count = s.chars().count();
        if len <= char_count {
            context
                .output
                .send(Value::from(s.chars().take(len).collect::<String>()))
        } else {
            let mut res = padding.repeat(len - char_count);
            res += s.as_ref();
            context.output.send(Value::from(res))
        }
    }
}

#[signature(
    types.string.rpad,
    can_block = false,
    output = Known(ValueType::String),
    short = "Returns a string truncated or right-padded to be the exact specified length.",
    example = "# Returns \"Helloooooo\"",
    example = "\"Hello\".rpad length=10 padding=o",
    example = "# Returns \"He\"",
    example = "\"Hello\".rpad 2",
)]
struct RPad {
    #[description("the length to pad to.")]
    length: i128,
    #[description("the character to pad with.")]
    #[default(" ")]
    padding: Text,
}

fn rpad(mut context: CommandContext) -> CrushResult<()> {
    let cfg: RPad = RPad::parse(context.remove_arguments(), &context.global_state.printer())?;
    let s = context.this.string()?;
    // See lpad's identical check above for why this can't be a plain `as usize` cast.
    let len = match usize::try_from(cfg.length) {
        Ok(len) => len,
        Err(_) => return command_error("The length can't be negative."),
    };
    let padding = cfg.padding.as_string()?;
    if padding.chars().count() != 1 {
        command_error("Padding string must be exactly one character long.")
    } else {
        let char_count = s.chars().count();
        if len <= char_count {
            context
                .output
                .send(Value::from(s.chars().take(len).collect::<String>()))
        } else {
            let mut res = s.to_string();
            res += padding.repeat(len - char_count).as_str();
            context.output.send(Value::from(res))
        }
    }
}

#[signature(
    types.string.repeat,
    can_block = false,
    output = Known(ValueType::String),
    short = "Returns this string repeated times times.",
    example = "\"Around the world\\n\".repeat 8",
)]
struct Repeat {
    #[description("the number of times to repeat the string.")]
    times: usize,
}

fn repeat(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Repeat = Repeat::parse(context.remove_arguments(), &context.global_state.printer())?;
    let s = context.this.string()?;
    context
        .output
        .send(Value::from(s.repeat(cfg.times).as_str()))
}

#[signature(
    types.string.ends_with, can_block = false,
    output = Known(ValueType::Bool),
    short = "True if this string ends with the specified suffix.",
)]
struct EndsWith {
    #[description("suffix to check for.")]
    suffix: Text,
}

fn ends_with(mut context: CommandContext) -> CrushResult<()> {
    let cfg: EndsWith =
        EndsWith::parse(context.remove_arguments(), &context.global_state.printer())?;
    let s = context.this.string()?;
    context.output.send(Value::Bool(s.ends_with(&cfg.suffix.as_string()?)))
}

#[signature(
    types.string.starts_with, can_block = false,
    output = Known(ValueType::Bool),
    short = "True if this string starts with the specified prefix.",
)]
struct StartsWith {
    #[description("prefix to check for.")]
    prefix: Text,
}

fn starts_with(mut context: CommandContext) -> CrushResult<()> {
    let cfg: StartsWith =
        StartsWith::parse(context.remove_arguments(), &context.global_state.printer())?;
    let s = context.this.string()?;
    context.output.send(Value::Bool(s.starts_with(&cfg.prefix.as_string()?)))
}

macro_rules! per_char_method {
    ($name:ident, $test:expr) => {
        fn $name(mut context: CommandContext) -> CrushResult<()> {
            context.arguments.check_len(0)?;
            let s = context.this.string()?;
            context.output.send(Value::Bool(s.chars().all($test)))
        }
    };
}

#[signature(
    types.string.is_alphanumeric,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if every character of this string is alphabetic or numeric.",
)]
struct IsAlphanumeric {}

per_char_method!(is_alphanumeric, |ch| ch.is_alphanumeric());

#[signature(
    types.string.is_alphabetic,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if every character of this string is alphabetic.",
)]
struct IsAlphabetic {}
per_char_method!(is_alphabetic, |ch| ch.is_alphabetic());

#[signature(
    types.string.is_ascii,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if every character of this string is part of the ascii character set.",
)]
struct IsAscii {}
per_char_method!(is_ascii, |ch| ch.is_ascii());

#[signature(
    types.string.is_lowercase,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if every character of this string is lower case.",
)]
struct IsLowercase {}
per_char_method!(is_lowercase, |ch| ch.is_lowercase());

#[signature(
    types.string.is_uppercase,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if every character of this string is upper case.",
)]
struct IsUppercase {}
per_char_method!(is_uppercase, |ch| ch.is_uppercase());

#[signature(
    types.string.is_whitespace,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if every character of this string is a whitespace character.",
)]
struct IsWhitespace {}
per_char_method!(is_whitespace, |ch| ch.is_whitespace());

#[signature(
    types.string.is_control,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if every character of this string is a control character.",
)]
struct IsControl {}
per_char_method!(is_control, |ch| ch.is_control());

/// Resolves one `usize`-typed argument's own literal value, by name or by its
/// position among unnamed arguments -- same shape as `math::number_argument_type`,
/// over a plain integer field instead of `Number`.
fn integer_argument_literal(
    arguments: &[ValidationArgument],
    field_name: &str,
    positional_index: usize,
) -> Option<i128> {
    let mut seen = 0usize;
    for arg in arguments {
        let is_this_one = match &arg.argument_type {
            Some(name) => name == field_name,
            None => {
                let matched = seen == positional_index;
                seen += 1;
                matched
            }
        };
        if !is_this_one {
            continue;
        }
        return match &arg.value {
            ArgumentValue::Value(Value::Integer(v)) => Some(*v),
            _ => None,
        };
    }
    None
}

/// `is_digit`'s own `dynamic_output`: the output type is always `Bool`, so this exists
/// purely for the side effect of checking `radix` ahead of time -- mirrors the
/// runtime's own `(1..=36).contains(&cfg.radix)` check, whenever `radix` is a literal.
fn is_digit_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    if let Some(radix) = integer_argument_literal(arguments, "radix", 0) {
        if !(1..=36).contains(&radix) {
            return command_error("Radix must be between 1 and 36.");
        }
    }
    Ok(Known(ValueType::Bool))
}

#[signature(
    types.string.is_digit,
    can_block = false,
    output = Known(ValueType::Bool),
    dynamic_output = is_digit_dynamic_output,
    short = "True if every character of this string is a digit in the specified radix.",
    long = "\"123\".is_digit # true"
)]
struct IsDigit {
    #[description("radix to use.")]
    #[default(10usize)]
    radix: usize,
}

fn is_digit(mut context: CommandContext) -> CrushResult<()> {
    let s = context.this.string()?;
    let cfg: IsDigit = IsDigit::parse(context.remove_arguments(), &context.global_state.printer())?;
    // `char::is_digit` panics (kills the thread) if its radix argument isn't in
    // 1..=36, regardless of overflow -- `cfg.radix` is an ordinary, in-range usize
    // here (e.g. radix=100), not a wraparound, so this has to be a real range
    // check, not a checked-arithmetic fix.
    if !(1..=36).contains(&cfg.radix) {
        return command_error("Radix must be between 1 and 36.");
    }
    context.output.send(Value::Bool(
        s.chars().all(|ch| ch.is_digit(cfg.radix as u32)),
    ))
}

/// `substr`'s own `dynamic_output`: the output type is always `String`, so this exists
/// purely for the side effect of checking `from`/`to` ahead of time -- mirrors the
/// runtime's own two checks: `from > to` (argument-only, always checkable regardless
/// of the receiver) and `to` beyond the string's own length (only checkable when the
/// receiver -- the string itself -- is also a literal, the same pattern as `string.
/// format`'s own receiver check).
fn substr_dynamic_output(
    receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let from = integer_argument_literal(arguments, "from", 0);
    let to = integer_argument_literal(arguments, "to", 1);

    if let (Some(from), Some(to)) = (from, to) {
        if to < from {
            return command_error("The `from` index must not be larger than the `to` index.");
        }
    }

    if let (Some(ArgumentValue::Value(Value::String(s))), Some(to)) = (receiver, to) {
        let char_count = s.chars().count() as i128;
        if to > char_count {
            return command_error("Substring goes beyond end of string");
        }
    }

    Ok(Known(ValueType::String))
}

#[signature(
    types.string.substr,
    can_block = false,
    output = Known(ValueType::String),
    dynamic_output = substr_dynamic_output,
    short = "Extract a substring from this string.",
)]
struct Substr {
    #[description("starting index (inclusive). If unspecified, from start of string.")]
    #[default(0usize)]
    from: usize,
    #[description("ending index (exclusive). If unspecified, to end of string.")]
    to: Option<usize>,
}

fn substr(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Substr = Substr::parse(context.remove_arguments(), &context.global_state.printer())?;
    let s = context.this.string()?;
    let char_count = s.chars().count();
    let to = cfg.to.unwrap_or(char_count);

    if to < cfg.from {
        return command_error("The `from` index must not be larger than the `to` index.");
    }
    if to > char_count {
        return command_error("Substring goes beyond end of string");
    }
    context.output.send(Value::from(
        s.chars().skip(cfg.from).take(to - cfg.from).collect::<String>(),
    ))
}

#[signature(
    types.string.__getitem__,
    can_block = false,
    output = Known(ValueType::String),
    short = "Extract a one character substring from this string.",
)]
struct GetItem {
    #[description("index.")]
    idx: usize,
}

fn __getitem__(mut context: CommandContext) -> CrushResult<()> {
    let cfg: GetItem = GetItem::parse(context.remove_arguments(), &context.global_state.printer())?;
    let s = context.this.string()?;
    match s.chars().nth(cfg.idx) {
        Some(ch) => context.output.send(Value::from(ch.to_string())),
        None => command_error("Index beyond end of string"),
    }
}

#[signature(
    types.string.__is__,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if the needle equals this string. Not meant to be called directly -- use the `like` command or the `=~` operator.",
)]
struct Is {
    #[description("the text to match this string against.")]
    needle: Text,
}

fn __is__(mut context: CommandContext) -> CrushResult<()> {
    let s = context.this.string()?;
    let cfg: Is = Is::parse(context.remove_arguments(), &context.global_state.printer())?;
    context
        .output
        .send(Value::Bool(s.eq(&cfg.needle.as_string()?)))
}

#[signature(
    types.string.__is_not__,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "False if the needle equals this string. Not meant to be called directly -- use the `like` command or the `!~` operator.",
)]
struct IsNot {
    #[description("the text to match this string against.")]
    needle: Text,
}

fn __is_not__(mut context: CommandContext) -> CrushResult<()> {
    let s = context.this.string()?;
    let cfg: IsNot = IsNot::parse(context.remove_arguments(), &context.global_state.printer())?;
    context
        .output
        .send(Value::Bool(!s.eq(&cfg.needle.as_string()?)))
}
