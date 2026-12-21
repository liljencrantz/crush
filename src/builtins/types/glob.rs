use super::text_pattern_filter::{filter_dynamic_output, filter_rows};
use crate::lang::any_str::AnyStr;
use crate::lang::command::OutputType::Known;
use crate::lang::command::OutputType::Passthrough;
use crate::lang::command::Command;
use crate::lang::data::list::List;
use crate::lang::data::table::find_string_columns;
use crate::lang::errors::CrushResult;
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
    needs_scope = false,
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
    let input = context.input_stream()?;
    let columns = find_string_columns(input.types(), cfg.columns);
    let output = context.initialize_output(input.types())?;
    filter_rows(input, output, &columns, |s| glob.matches(s))
}

#[signature(
    types.glob.new,
    can_block = false,
    output = Known(ValueType::Glob),
    short = "Create a glob from a string.",
    long = "`*` matches any run of characters within a path component, `**` any run of characters across components, and `?` any single character. A `\\` makes the character after it literal: `\\*`, `\\?` and `\\\\` match a `*`, `?` or `\\` (in a glob literal too, `a\\*b*`). A raw byte (a file name byte that isn't valid UTF-8) is one character: write one as `\\yXX` in the string, e.g. `$glob.new \"report\\yff*\"`.",
)]
struct New {
    #[description("the string representation of the glob.")]
    glob: Text,
}

fn new(mut context: CommandContext) -> CrushResult<()> {
    let cfg: New = New::parse(context.remove_arguments(), &context.global_state.printer())?;
    context.output.send(Value::Glob(Glob::new(&cfg.glob.as_string()?).into()))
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
    needs_scope = false,
    output = Known(ValueType::list(ValueType::String)),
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
            ValueType::String,
            files.drain(..).map(|f| Value::from(f)).collect::<Vec<_>>(),
        )
        .into(),
    )
}

// `filter_dynamic_output`'s own unit tests live in `text_pattern_filter`, the module
// that now owns it (shared verbatim with `re.rs`'s `filter`).
