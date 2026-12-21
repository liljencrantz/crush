use std::sync::Arc;
use crate::lang::any_sequence::AnySequence;
use crate::lang::any_str::AnyStr;
use crate::lang::argument::{Argument, ArgumentValue};
use crate::lang::ast::source::Source;
use crate::lang::command::OutputType::Unknown;
use crate::lang::command::{CrushCommand, Parameter};
use crate::lang::data::table::{ColumnType, Row};
use crate::lang::errors::CrushResult;
use crate::lang::state::scope::Entry;
use crate::lang::state::scope::Scope;
use crate::lang::value::{Value, ValueType};

/// Converts one row's cells into named `Argument`s, keyed by `input_type`'s own
/// column names -- shared by `where`/`predicate`/`each`/`fold`'s own per-row command
/// invocation, all of which otherwise built this exact `Vec<Argument>` by hand.
pub(super) fn row_to_named_arguments(
    row: &Row,
    input_type: &[ColumnType],
    source: &Source,
) -> Vec<Argument> {
    Vec::from(row.clone())
        .drain(..)
        .zip(input_type.iter())
        .map(|(c, t)| Argument::named(t.name(), c, source))
        .collect()
}

/// A stream argument's own statically-known column list, if any -- `ArgumentValue::
/// Type` is the shape a locally type-locked variable gives (see `value_def_to_
/// argument_value`); `ArgumentValue::Value` is included too even though a literal
/// stream value is rare in practice, for completeness. Shared by `union`, `join`, and
/// `zip`'s own `dynamic_output` implementations, all of which need the same check.
pub(super) fn stream_columns(value: &ArgumentValue) -> Option<Arc<[ColumnType]>> {
    let owned_type = match value {
        ArgumentValue::Type(t) => t.clone(),
        ArgumentValue::Value(v) => v.value_type(),
        ArgumentValue::Unknown => return None,
    };
    match owned_type {
        ValueType::TableInputStream(c) | ValueType::TableOutputStream(c) | ValueType::Table(c) => {
            Some(c)
        }
        _ => None,
    }
}

mod aggregation;
mod count;
mod drop;
mod each;
mod fold;
mod group;
mod head;
mod join;
mod predicate;
mod rename;
mod reverse;
mod sample;
mod select;
mod seq;
mod skip;
mod sort;
mod tail;
mod tee;
mod union;
mod uniq;
mod r#where;
mod zip;

fn select_command() -> Value {
    Value::Command(<dyn CrushCommand>::command(
        select::select,
        true,
        true,
        AnySequence::Borrowed(&[
            AnyStr::Borrowed("stream"),
            AnyStr::Borrowed("select"),
        ]),
        "$stream.select [copy_fields:string...] [*] [new_field=command]",
        "Pass on some old fields and calculate new ones for each line of input.",
        Some(
            r#"# Examples

    # Show only the filename and discard all other columns
    files | select file

    # Add an extra column to the output of files that shows the time passed since last modification
    files | select * age={(time.now() - modified)}"#,
        ),
        Unknown,
        // `named: true` is the only thing that matters here: it's what
        // `allowed_named_argument`/`named_argument_type` (both in
        // util::highlight) check for a command, like this one, that takes
        // arbitrary named arguments rather than a fixed set -- without it,
        // every named argument (`foo={...}`) was highlighted as an error,
        // since none of them could ever match a (nonexistent) known name.
        AnySequence::Borrowed(&[Parameter {
            name: AnyStr::Borrowed(""),
            value_type: ValueType::Any,
            default: None,
            allowed: None,
            description: Some(
                AnyStr::Borrowed("a new or replaced column, computed from a closure, or an existing column's name to copy"),
            ),
            complete: None,
            named: true,
            unnamed: true,
            dirs_only: false,
            file_completion: false,
            executable: false,
            annotated: false,
        }]),
        Some(select::select_dynamic_output),
        None,
    ))
}

static STREAM_COMMANDS: phf::Map<&'static str, Entry> = phf::phf_map! {
    "count" => Entry::Value(|| Ok(Value::Command(count::Count::create_command()))),
    "drop" => Entry::Value(|| Ok(Value::Command(drop::Drop::create_command()))),
    "each" => Entry::Value(|| Ok(Value::Command(each::Each::create_command()))),
    "fold" => Entry::Value(|| Ok(Value::Command(fold::Fold::create_command()))),
    "head" => Entry::Value(|| Ok(Value::Command(head::Head::create_command()))),
    "tail" => Entry::Value(|| Ok(Value::Command(tail::Tail::create_command()))),
    "where" => Entry::Value(|| Ok(Value::Command(r#where::Where::create_command()))),
    "skip" => Entry::Value(|| Ok(Value::Command(skip::Skip::create_command()))),
    "sort" => Entry::Value(|| Ok(Value::Command(sort::Sort::create_command()))),
    "reverse" => Entry::Value(|| Ok(Value::Command(reverse::Reverse::create_command()))),
    "group" => Entry::Value(|| Ok(Value::Command(group::Group::create_command()))),
    "uniq" => Entry::Value(|| Ok(Value::Command(uniq::Uniq::create_command()))),
    "join" => Entry::Value(|| Ok(Value::Command(join::Join::create_command()))),
    "any_match" => Entry::Value(|| Ok(Value::Command(predicate::AnyMatch::create_command()))),
    "all_match" => Entry::Value(|| Ok(Value::Command(predicate::AllMatch::create_command()))),
    "sample" => Entry::Value(|| Ok(Value::Command(sample::Sample::create_command()))),
    "tee" => Entry::Value(|| Ok(Value::Command(tee::Tee::create_command()))),
    "sum" => Entry::Value(|| Ok(Value::Command(aggregation::Sum::create_command()))),
    "avg" => Entry::Value(|| Ok(Value::Command(aggregation::Avg::create_command()))),
    "median" => Entry::Value(|| Ok(Value::Command(aggregation::Median::create_command()))),
    "min" => Entry::Value(|| Ok(Value::Command(aggregation::Min::create_command()))),
    "max" => Entry::Value(|| Ok(Value::Command(aggregation::Max::create_command()))),
    "prod" => Entry::Value(|| Ok(Value::Command(aggregation::Prod::create_command()))),
    "concat" => Entry::Value(|| Ok(Value::Command(aggregation::Concat::create_command()))),
    "select" => Entry::Value(|| Ok(select_command())),
    "seq" => Entry::Value(|| Ok(Value::Command(seq::Seq::create_command()))),
    "zip" => Entry::Value(|| Ok(Value::Command(zip::Zip::create_command()))),
    "union" => Entry::Value(|| Ok(Value::Command(union::Union::create_command()))),
    "rename" => Entry::Value(|| Ok(Value::Command(rename::Rename::create_command()))),
};

pub fn declare(root: &Scope) -> CrushResult<()> {
    let e = root.create_lazy_namespace(
        "stream",
        "Stream handling commands.",
        Some(
            "Crush's pipes carry typed streams of rows, not bytes -- `stream` is where the \
             SQL-like operations on those streams live: filtering (`where`), sorting, \
             grouping, aggregating, joining two streams, deduplicating, and more. This \
             namespace is imported into the global scope, so every command here works equally \
             well as `$stream.sort` or the bare word `sort` -- most Crush pipelines are built \
             by chaining these together with `|`."
                .into(),
        ),
        &STREAM_COMMANDS,
    )?;
    root.r#use(&e);
    Ok(())
}
