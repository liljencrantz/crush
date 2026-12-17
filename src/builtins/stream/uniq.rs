use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Passthrough;
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::data::table::ColumnVec;
use crate::lang::data::table::Row;
use crate::lang::errors::{CrushResult, command_error};
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use signature::signature;
use std::collections::HashSet;

/// Computes `uniq`'s real output type -- always the same as its input, since `uniq`
/// never changes the schema, only drops rows -- while checking ahead of time what the
/// runtime would otherwise only discover mid-stream: if `field` is given, that it names
/// a real column and that column's declared type is actually hashable (mirroring the
/// runtime's own `is_hashable()` check); if `field` is absent (compare whole rows) and
/// the input's full column list is statically known, that every column is hashable.
/// Only ever flags a column whose *declared* type is concretely non-hashable (e.g.
/// `Dict`/`List`/`Command`) -- a column declared `Any` is left unchecked here exactly
/// like the runtime leaves it unchecked ahead of time, deferring to the real, per-row
/// value's own type, since `Any.is_hashable()` is `true` by design and the actual
/// values aren't known until execution.
fn uniq_dynamic_output(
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

    let field = arguments.iter().find(|a| {
        a.argument_type.as_deref() == Some("field") || a.argument_type.is_none()
    });

    match field {
        Some(arg) => {
            if let ArgumentValue::Value(Value::String(name)) = &arg.value {
                match columns.find(name) {
                    Err(_) => {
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
                    Ok(idx) if !columns[idx].cell_type.is_hashable() => {
                        return arg.error(format!(
                            "Can't deduplicate on column `{}`: its type `{}` is not hashable.",
                            columns[idx].name(),
                            columns[idx].cell_type,
                        ));
                    }
                    Ok(_) => {}
                }
            }
        }
        None => {
            for col in columns {
                if !col.cell_type.is_hashable() {
                    return command_error(format!(
                        "Can't deduplicate whole rows: column `{}` has type `{}`, which is not hashable.",
                        col.name(),
                        col.cell_type,
                    ));
                }
            }
        }
    }

    Ok(OutputType::Known(t))
}

#[signature(
    stream.uniq,
    needs_scope = false,
    output = Passthrough,
    dynamic_output = uniq_dynamic_output,
    short = "Only output the first row whenever multiple rows has the same value for the specified column.",
    long = "If no column is given, the entire rows are compared.",
    long = "",
    long = "This command does not just remove consecutive repeated column values, any repeated column values over the entire stream are removed.",
    example = "$host.procs | uniq user")]
pub struct Uniq {
    #[description("the field to compare.")]
    field: Option<String>,
}

pub fn uniq(mut context: CommandContext) -> CrushResult<()> {
    let mut input = context.input_stream()?;
    let cfg = Uniq::parse(context.remove_arguments(), &context.global_state.printer())?;
    let output = context.initialize_output(input.types())?;
    match cfg.field.map(|f| input.types().find(&f)).transpose()? {
        None => {
            let mut seen: HashSet<Row> = HashSet::new();
            while let Some(row) = input.next_row()? {
                // A column's *declared* type can be `$any` (e.g. any closure-computed
                // `select` column), which is always hashable -- the actual value only
                // exists at runtime, so this has to be checked per row rather than once
                // up front, the same way sum/avg handle `$any` columns.
                for cell in row.cells() {
                    if !cell.value_type().is_hashable() {
                        return command_error(format!(
                            "Can't deduplicate whole rows: encountered a value of type `{}`, which is not hashable.",
                            cell.value_type().brief(),
                        ));
                    }
                }
                if !seen.contains(&row) {
                    seen.insert(row.clone());
                    output.send(row)?;
                }
            }
        }
        Some(idx) => {
            let mut seen: HashSet<Value> = HashSet::new();
            while let Some(row) = input.next_row()? {
                if !row.cells()[idx].value_type().is_hashable() {
                    return command_error(format!(
                        "Can't deduplicate on column `{}`: encountered a value of type `{}`, which is not hashable.",
                        input.types()[idx].name(),
                        row.cells()[idx].value_type(),
                    ));
                }
                if !seen.contains(&row.cells()[idx]) {
                    seen.insert(row.cells()[idx].clone());
                    output.send(row)?;
                }
            }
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

    fn columns_with_unhashable() -> Vec<ColumnType> {
        let mut c = columns();
        c.push(ColumnType::new_from_string(
            "handler".to_string(),
            ValueType::Command,
            "".to_string(),
        ));
        c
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
    fn passes_through_known_input_when_no_field_given() {
        let args: Vec<ValidationArgument> = vec![];
        match uniq_dynamic_output(None, PipeInputType::Known(ValueType::TableInputStream(columns().into())), &args)
            .unwrap()
        {
            OutputType::Known(ValueType::TableInputStream(c)) => assert_eq!(c.len(), 2),
            other => panic!("expected Known(TableInputStream), got {:?}", other),
        }
    }

    #[test]
    fn errors_on_unknown_field() {
        let args = vec![unnamed_arg(ArgumentValue::Value(crate::value_literal!("nonexistent")))];
        assert!(
            uniq_dynamic_output(None, PipeInputType::Known(ValueType::TableInputStream(columns().into())), &args)
                .is_err()
        );
    }

    #[test]
    fn errors_on_unhashable_field() {
        let args = vec![unnamed_arg(ArgumentValue::Value(crate::value_literal!("handler")))];
        let err = uniq_dynamic_output(
            None,
            PipeInputType::Known(ValueType::TableInputStream(columns_with_unhashable().into())),
            &args,
        )
        .unwrap_err();
        assert!(err.message().contains("not hashable"));
    }

    #[test]
    fn errors_on_unhashable_column_when_comparing_whole_rows() {
        let args: Vec<ValidationArgument> = vec![];
        let err = uniq_dynamic_output(
            None,
            PipeInputType::Known(ValueType::TableInputStream(columns_with_unhashable().into())),
            &args,
        )
        .unwrap_err();
        assert!(err.message().contains("not hashable"));
    }

    #[test]
    fn unknown_input_type_is_passthrough() {
        let args: Vec<ValidationArgument> = vec![];
        match uniq_dynamic_output(None, PipeInputType::Unknown, &args).unwrap() {
            OutputType::Passthrough => {}
            other => panic!("expected Passthrough, got {:?}", other),
        }
    }
}
