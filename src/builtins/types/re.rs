use crate::lang::any_str::AnyStr;
use crate::lang::command::Command;
use crate::lang::command::OutputType::Known;
use crate::lang::command::OutputType::Passthrough;
use crate::lang::data::table::find_string_columns;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::signature::text::Text;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::this::This;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use ordered_map::OrderedMap;
use regex::Regex;
use signature::signature;
use std::sync::OnceLock;

pub fn methods() -> &'static OrderedMap<AnyStr, Command> {
    static CELL: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut res: OrderedMap<AnyStr, Command> = OrderedMap::new();
        ReplaceSignature::declare_method(&mut res);
        ReplaceAllSignature::declare_method(&mut res);
        Filter::declare_method(&mut res);
        New::declare_method(&mut res);
        Is::declare_method(&mut res);
        IsNot::declare_method(&mut res);

        res
    })
}

#[signature(
    types.re.new,
    can_block = false,
    output = Known(ValueType::Regex),
    short = "Compile a string into a new regular expression instance.",
)]
struct New {
    #[description("the new regular expression as a string.")]
    pattern: String,
}

fn new(mut context: CommandContext) -> CrushResult<()> {
    let cfg: New = New::parse(context.remove_arguments(), &context.global_state.printer())?;
    let res = match Regex::new(&cfg.pattern) {
        Ok(r) => Value::Regex(std::sync::Arc::from((cfg.pattern, r))),
        Err(e) => return command_error(e.to_string()),
    };
    context.output.send(res)
}

#[signature(
    types.re.__is__,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if the needle matches this regular expression. Not meant to be called directly -- use the `like` command or the `=~` operator.",
)]
struct Is {
    #[description("the string to match against.")]
    needle: Text,
}

fn __is__(mut context: CommandContext) -> CrushResult<()> {
    let re = context.this.re()?.1;
    let cfg: Is = Is::parse(context.remove_arguments(), &context.global_state.printer())?;
    context
        .output
        .send(Value::Bool(re.is_match(&cfg.needle.as_string()?)))
}

#[signature(
    types.re.__is_not__,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if the needle does not match this regular expression. Not meant to be called directly -- use the `like` command or the `!~` operator.",
)]
struct IsNot {
    #[description("the string to match against.")]
    needle: Text,
}

fn __is_not__(mut context: CommandContext) -> CrushResult<()> {
    let re = context.this.re()?.1;
    let cfg: IsNot = IsNot::parse(context.remove_arguments(), &context.global_state.printer())?;
    context
        .output
        .send(Value::Bool(!re.is_match(&cfg.needle.as_string()?)))
}

#[signature(
    types.re.replace,
    can_block = false,
    output = Known(ValueType::String),
    short = "Replace the first match of the regex in text with the replacement.",
    long = "The replacement string may reference capture groups from the match: `$0` for \
    the whole match, `$1`, `$2`, ... for positional groups, or `$name` for a named group \
    (`(?P<name>...)`). Use `${1}` (or `${name}`) instead of `$1` when the reference is \
    immediately followed by a character that would otherwise be read as part of the \
    group number or name.",
    example = "# Replaces the first run of digits",
    example = "^([0-9]+).replace \"a123b456\" \"X\"",
    example = "# Swap the two halves of a dash-separated pair, using capture groups",
    example = "^((.*)-(.*)).replace \"123-456\" \"$2-$1\"",
)]
struct ReplaceSignature {
    #[description("the text to perform replacement on.")]
    text: String,
    #[description("the replacement text; may reference capture groups, see above.")]
    replacement: String,
}

fn replace(mut context: CommandContext) -> CrushResult<()> {
    let re = context.this.re()?.1;
    let args: ReplaceSignature =
        ReplaceSignature::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(Value::from(
        re.replace(&args.text, args.replacement.as_str()).as_ref(),
    ))
}

#[signature(
    types.re.replace_all,
    can_block = false,
    output = Known(ValueType::String),
    short = "Replace all matches of the regex in text with the replacement.",
    long = "The replacement string may reference capture groups from each match: `$0` for \
    the whole match, `$1`, `$2`, ... for positional groups, or `$name` for a named group \
    (`(?P<name>...)`). Use `${1}` (or `${name}`) instead of `$1` when the reference is \
    immediately followed by a character that would otherwise be read as part of the \
    group number or name.",
    example = "# Replaces every run of digits",
    example = "^([0-9]+).replace_all \"a123b456c789\" \"X\"",
    example = "# Swap key and value in every space-separated pair",
    example = "^(([a-z]+)=([0-9]+)).replace_all \"a=1 b=2 c=3\" \"$2=$1\"",
)]
struct ReplaceAllSignature {
    #[description("the text to perform replacement on.")]
    text: String,
    #[description("the replacement text; may reference capture groups, see above.")]
    replacement: String,
}

fn replace_all(mut context: CommandContext) -> CrushResult<()> {
    let re = context.this.re()?.1;
    let args: ReplaceAllSignature =
        ReplaceAllSignature::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(Value::from(
        re.replace_all(&args.text, args.replacement.as_str())
            .as_ref(),
    ))
}

#[signature(
    types.re.filter,
    can_block = true,
    output = Passthrough,
    short = "Filter input stream based on this regex.",
    long = "Search all textual (string and file) columns for matches of the regex, and output the rows that match.",
    example = "# Recursively search current directory for all files containing four `a` characters in a row",
    example = "files --recurse | ^(aaaa).filter",
)]
struct Filter {
    #[unnamed()]
    #[description(
        "Columns to filter on. Column must be textual. If no columns are specified, all textual columns are used."
    )]
    columns: Vec<String>,
}

pub fn filter(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Filter = Filter::parse(context.remove_arguments(), &context.global_state.printer())?;
    let re = context.this.re()?.1;
    let mut input = context.input_stream()?;
    let columns = find_string_columns(input.types(), cfg.columns);
    let output = context.initialize_output(input.types())?;
    while let Some(row) = input.next_row()? {
        let mut found = false;
        for idx in &columns {
            match &row.cells()[*idx] {
                Value::String(s) => {
                    if re.is_match(&s) {
                        found = true;
                        break;
                    }
                }
                Value::File(s) => {
                    s.to_str().map(|s| {
                        if re.is_match(s) {
                            found = true;
                        }
                    });
                    if found {
                        break;
                    }
                }
                v => {
                    return command_error(format!(
                        "Expected column `{}` to be `oneof $string $file`, but was `{}`.",
                        input.types()[*idx].name(),
                        v.value_type(),
                    ));
                }
            }
        }
        if found {
            output.send(row)?;
        }
    }
    Ok(())
}
