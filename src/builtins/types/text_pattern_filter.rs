//! Shared machinery behind `glob.filter` and `re.filter`, which differ only in what
//! "matches" means for a given pattern value (`Glob::matches` vs `Regex::is_match`).

use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::data::table::ColumnType;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::pipe::{Stream, TableOutputStream};
use crate::lang::value::Value;
use crate::lang::value::ValueType;

/// Checks `filter`'s own `columns` argument ahead of time: every literal column name
/// given must actually exist in the input, and must be textual (string/file) --
/// `find_string_columns` (used by the real, runtime `filter`) currently *silently
/// drops* any requested name that doesn't exist, rather than erroring, so without this
/// check a typo'd column name was never caught at all, not even at runtime. Falls back
/// to `Passthrough` whenever the input type isn't statically known, since nothing can
/// be ruled out yet.
pub fn filter_dynamic_output(
    _receiver: Option<ArgumentValue>,
    input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    let t = match input {
        PipeInputType::Known(t) => t,
        PipeInputType::Unknown => return Ok(OutputType::Passthrough),
        PipeInputType::None => return command_error("Expected a stream as input."),
    };

    let columns: &[ColumnType] = match &t {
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

/// Drives `glob.filter`/`re.filter`'s own row loop: reads every row of `input`, tests
/// each of `columns` (string/file cells only) against `matches`, and forwards any row
/// with at least one matching cell to `output`. `matches` is "does this string match
/// the receiver's own pattern" -- `|s| glob.matches(s)` or `|s| re.is_match(s)`.
pub fn filter_rows(
    mut input: Stream,
    output: TableOutputStream,
    columns: &[usize],
    matches: impl Fn(&str) -> bool,
) -> CrushResult<()> {
    while let Some(row) = input.next_row()? {
        let mut found = false;
        for idx in columns {
            match &row.cells()[*idx] {
                Value::String(s) => {
                    if matches(s) {
                        found = true;
                        break;
                    }
                }
                Value::File(s) => {
                    s.to_str().map(|s| {
                        if matches(s) {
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
                        v.value_type().brief(),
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
        match filter_dynamic_output(None, PipeInputType::Known(ValueType::TableInputStream(columns().into())), &args)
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
            filter_dynamic_output(None, PipeInputType::Known(ValueType::TableInputStream(columns().into())), &args)
                .is_err()
        );
    }

    #[test]
    fn errors_on_non_textual_column() {
        let args = vec![unnamed_arg(ArgumentValue::Value(crate::value_literal!("size")))];
        let err = filter_dynamic_output(None, PipeInputType::Known(ValueType::TableInputStream(columns().into())), &args)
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
