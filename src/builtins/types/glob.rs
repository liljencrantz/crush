use crate::lang::any_str::AnyStr;
use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Known;
use crate::lang::command::OutputType::Passthrough;
use crate::lang::command::{Command, OutputType, PipeInputType};
use crate::lang::data::list::List;
use crate::lang::data::table::find_string_columns;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::signature::text::Text;
use crate::lang::state::contexts::CommandContext;
use crate::lang::state::this::This;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use crate::util::file::cwd;
use crate::util::glob::Glob;
use ordered_map::OrderedMap;
use signature::signature;
use std::path::PathBuf;
use std::sync::OnceLock;

/// Checks `filter`'s own `columns` argument ahead of time: every literal column name
/// given must actually exist in the input, and must be textual (string/file) --
/// `find_string_columns` (used by the real, runtime `filter`) currently *silently
/// drops* any requested name that doesn't exist, rather than erroring, so without this
/// check a typo'd column name was never caught at all, not even at runtime. Falls back
/// to `Passthrough` whenever the input type isn't statically known, since nothing can
/// be ruled out yet.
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
        New::declare_method(&mut res);
        Is::declare_method(&mut res);
        IsNot::declare_method(&mut res);
        Files::declare_method(&mut res);
        Filter::declare_method(&mut res);

        res
    })
}

#[signature(
    types.glob.filter,
    can_block = true,
    output = Passthrough,
    dynamic_output = filter_dynamic_output,
    short = "Filter input stream based on this glob.",
    long = "Search all textual (string and file) columns for matches of the glob, and output the rows that match.",
    example = "# Recursively search current directory for all files containing four `a` characters in a row",
    example = "files --recursive | $(*aaaa*).filter",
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
    let glob = context.this.glob()?;
    let mut input = context.input_stream()?;
    let columns = find_string_columns(input.types(), cfg.columns);
    let output = context.initialize_output(input.types())?;
    while let Some(row) = input.next_row()? {
        let mut found = false;
        for idx in &columns {
            match &row.cells()[*idx] {
                Value::String(s) => {
                    if glob.matches(&s) {
                        found = true;
                        break;
                    }
                }
                Value::File(s) => {
                    s.to_str().map(|s| {
                        if glob.matches(s) {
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

#[signature(
    types.glob.new,
    can_block = false,
    output = Known(ValueType::Glob),
    short = "Create a glob from a string.",
)]
struct New {
    #[description("the string representation of the glob.")]
    glob: String,
}

fn new(mut context: CommandContext) -> CrushResult<()> {
    let cfg: New = New::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(Value::Glob(Glob::new(&cfg.glob).into()))
}

#[signature(
    types.glob.__is__,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "True if the needle matches this glob. Not meant to be called directly -- use the `like` command or the `=~` operator.",
)]
struct Is {
    #[description("the text to match this glob against.")]
    needle: Text,
}

fn __is__(mut context: CommandContext) -> CrushResult<()> {
    let g = context.this.glob()?;
    let cfg: Is = Is::parse(context.remove_arguments(), &context.global_state.printer())?;
    context
        .output
        .send(Value::Bool(g.matches(&cfg.needle.as_string()?)))
}

#[signature(
    types.glob.__is_not__,
    can_block = false,
    output = Known(ValueType::Bool),
    short = "False if the needle matches this glob. Not meant to be called directly -- use the `like` command or the `!~` operator.",
)]
struct IsNot {
    #[description("the text to match this glob against.")]
    needle: Text,
}

fn __is_not__(mut context: CommandContext) -> CrushResult<()> {
    let g = context.this.glob()?;
    let cfg: IsNot = IsNot::parse(context.remove_arguments(), &context.global_state.printer())?;
    context
        .output
        .send(Value::Bool(!g.matches(&cfg.needle.as_string()?)))
}

#[signature(
    types.glob.files,
    can_block = true,
    output = Known(ValueType::List(Box::from(ValueType::File))),
    short = "Perform file matching of this glob.",
)]
struct Files {
    #[description("the directory to match in. Use current working directory if unspecified.")]
    #[directories_only]
    directory: Option<PathBuf>,
}

fn files(mut context: CommandContext) -> CrushResult<()> {
    let cfg: Files = Files::parse(context.remove_arguments(), &context.global_state.printer())?;
    let g = context.this.glob()?;
    let mut files = Vec::new();
    g.glob_files(&cfg.directory.unwrap_or(cwd()?), &mut files)?;
    context.output.send(
        List::new(
            ValueType::File,
            files.drain(..).map(|f| Value::from(f)).collect::<Vec<_>>(),
        )
        .into(),
    )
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
