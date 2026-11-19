use crate::lang::any_str::AnyStr;
use crate::lang::argument::Argument;
use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Known;
use crate::lang::command::OutputType::Passthrough;
use crate::lang::command::{Command, OutputType, PipeInputType};
use crate::lang::data::table::find_string_columns;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::pipe::pipe;
use crate::lang::signature::text::Text;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::this::This;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use ordered_map::OrderedMap;
use regex::Regex;
use signature::signature;
use std::sync::OnceLock;

/// Checks `filter`'s own `columns` argument ahead of time -- same shape as `glob.rs`'s
/// own `filter_dynamic_output`, see its doc comment for why this closes a real,
/// currently-silent gap (`find_string_columns` drops an unknown column name rather
/// than erroring).
fn filter_dynamic_output(
    _receiver: Option<ArgumentValue>,
    input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let t = match input {
        PipeInputType::Known(t) => t,
        PipeInputType::Unknown => return Ok(OutputType::Passthrough),
        PipeInputType::None => return command_error("Expected a stream as input."),
    };

    let columns: &[crate::lang::data::table::ColumnType] = match &t {
        ValueType::TableInputStream(columns)
        | ValueType::TableOutputStream(columns)
        | ValueType::Table(columns) => columns,
        _ => return command_error("Expected a stream as input."),
    };

    for arg in arguments {
        if arg.argument_type.is_some() {
            continue;
        }
        if let ArgumentValue::Value(Value::String(name)) = &arg.value {
            match columns.iter().find(|c| c.name() == name.as_str()) {
                None => {
                    return arg.error(format!(
                        "Unknown column `{}`, available columns are {}",
                        name,
                        columns
                            .iter()
                            .map(|c| c.name().to_string())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ));
                }
                Some(col) if !matches!(col.cell_type, ValueType::String | ValueType::File) => {
                    return arg.error(format!(
                        "Expected column `{}` to be `oneof $string $file`, but was `{}`.",
                        col.name(),
                        col.cell_type,
                    ));
                }
                Some(_) => {}
            }
        }
    }

    Ok(OutputType::Known(t))
}

pub fn methods() -> &'static OrderedMap<AnyStr, Command> {
    static CELL: OnceLock<OrderedMap<AnyStr, Command>> = OnceLock::new();
    CELL.get_or_init(|| {
        let mut res: OrderedMap<AnyStr, Command> = OrderedMap::new();
        ReplaceSignature::declare_method(&mut res);
        ReplaceAllSignature::declare_method(&mut res);
        ReplaceAllWithSignature::declare_method(&mut res);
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
    types.re.replace_all_with,
    can_block = true,
    output = Known(ValueType::String),
    short = "Replace all matches of the regex in text, computing each match's replacement with a closure.",
    long = "`body` is called once per match, with the whole match and each of its capture \
    groups (in order) as positional arguments; a capture group that didn't participate in \
    a particular match (an optional group matched via a different alternative) is passed \
    as `empty`. Its return value -- which must be a string -- becomes that match's \
    replacement; returning the first argument (the whole match) unchanged leaves that \
    particular match untouched.",
    long = "Unlike `replace_all`, whose replacement is a single fixed template (literal \
    text plus backreferences) applied identically to every match, `body` can decide \
    per match -- e.g. replacing only matches found in a lookup table and leaving every \
    other match exactly as it was, which `replace_all` has no way to express.",
    example = "# Upper-case every run of letters",
    example = "^([a-z]+).replace_all_with \"ab12cd34\" {|$whole| $whole.upper}",
)]
struct ReplaceAllWithSignature {
    #[description("the text to perform replacement on.")]
    text: String,
    #[description(
        "called once per match with the whole match and its capture groups as positional arguments; its return value is that match's replacement."
    )]
    body: Command,
}

fn invoke_replace_all_with_body(
    body: &Command,
    source: &crate::lang::ast::source::Source,
    caps: &regex::Captures,
    base_context: &CommandContext,
) -> CrushResult<String> {
    let arguments: Vec<Argument> = (0..caps.len())
        .map(|i| {
            let v = match caps.get(i) {
                Some(m) => Value::from(m.as_str()),
                None => Value::Empty,
            };
            Argument::unnamed(v, source)
        })
        .collect();

    let (sender, receiver) = pipe();
    body.clone().eval(
        base_context
            .clone()
            .with_args(arguments, None)
            .with_output(sender),
    )?;
    match receiver.recv()? {
        Value::String(s) => Ok(s.to_string()),
        v => command_error(format!(
            "Expected replace_all_with's body to return a `string`, but got `{}`.",
            v.value_type()
        )),
    }
}

fn replace_all_with(mut context: CommandContext) -> CrushResult<()> {
    let re = context.this.re()?.1;
    let source = context.arguments[0].source.clone();
    let args: ReplaceAllWithSignature =
        ReplaceAllWithSignature::parse(context.remove_arguments(), &context.global_state.printer())?;
    let base_context = context.empty();

    let mut error: Option<crate::lang::errors::CrushError> = None;
    let replaced = re.replace_all(&args.text, |caps: &regex::Captures| -> String {
        if error.is_some() {
            return String::new();
        }
        match invoke_replace_all_with_body(&args.body, &source, caps, &base_context) {
            Ok(s) => s,
            Err(e) => {
                error = Some(e);
                String::new()
            }
        }
    });

    if let Some(e) = error {
        return Err(e);
    }
    context.output.send(Value::from(replaced.as_ref()))
}

#[signature(
    types.re.filter,
    can_block = true,
    output = Passthrough,
    dynamic_output = filter_dynamic_output,
    short = "Filter input stream based on this regex.",
    long = "Search all textual (string and file) columns for matches of the regex, and output the rows that match.",
    example = "# Recursively search current directory for all files containing four `a` characters in a row",
    example = "files --recursive | ^(aaaa).filter",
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};
    use crate::lang::data::table::ColumnType;
    use std::sync::Arc;

    fn columns() -> Vec<ColumnType> {
        vec![
            ColumnType::new_from_string("file".to_string(), ValueType::String, "".to_string()),
            ColumnType::new_from_string("size".to_string(), ValueType::Integer, "".to_string()),
        ]
    }

    fn unnamed_arg(value: ArgumentValue) -> ValidationArgument {
        ValidationArgument {
            argument_type: None,
            switch_style: SwitchStyle::None,
            value,
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    #[test]
    fn passes_through_known_input_when_column_is_valid_and_textual() {
        let args = vec![unnamed_arg(ArgumentValue::Value(crate::value_literal!("file")))];
        match filter_dynamic_output(None, PipeInputType::Known(ValueType::TableInputStream(columns())), &args)
            .unwrap()
        {
            OutputType::Known(ValueType::TableInputStream(c)) => assert_eq!(c.len(), 2),
            other => panic!("expected Known(TableInputStream), got {:?}", other),
        }
    }

    #[test]
    fn errors_on_unknown_column() {
        let args = vec![unnamed_arg(ArgumentValue::Value(crate::value_literal!("nonexistent")))];
        assert!(
            filter_dynamic_output(None, PipeInputType::Known(ValueType::TableInputStream(columns())), &args)
                .is_err()
        );
    }

    #[test]
    fn errors_on_non_textual_column() {
        let args = vec![unnamed_arg(ArgumentValue::Value(crate::value_literal!("size")))];
        let err = filter_dynamic_output(None, PipeInputType::Known(ValueType::TableInputStream(columns())), &args)
            .unwrap_err();
        assert!(err.message().contains("oneof"));
    }

    #[test]
    fn unknown_input_type_is_passthrough() {
        let args: Vec<ValidationArgument> = vec![];
        match filter_dynamic_output(None, PipeInputType::Unknown, &args).unwrap() {
            OutputType::Passthrough => {}
            other => panic!("expected Passthrough, got {:?}", other),
        }
    }
}
