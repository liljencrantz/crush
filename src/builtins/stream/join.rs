use crate::lang::argument::{ArgumentValue, ValidationArgument};
use crate::lang::command::OutputType::Unknown;
use crate::lang::command::{OutputType, PipeInputType};
use crate::lang::data::table::ColumnType;
use crate::lang::data::table::ColumnVec;
use crate::lang::data::table::Row;
use crate::lang::errors::CrushError;
use crate::lang::errors::CrushResult;
use crate::lang::errors::command_error;
use crate::lang::ordered_string_map::OrderedStringMap;
use crate::lang::pipe::Stream;
use crate::lang::pipe::TableOutputStream;
use crate::lang::printer::Printer;
use crate::lang::state::argument_vector::ArgumentVector;
use crate::lang::state::contexts::CommandContext;
use crate::lang::value::Value;
use crate::lang::value::ValueType;
use ordered_map::{Entry, OrderedMap};
use signature::signature;

fn combine(l: &Row, r: &Row, right_idx: usize) -> Row {
    let mut l = l.clone();
    for (idx, c) in r.cells().iter().enumerate() {
        if idx != right_idx {
            l.push(c.clone());
        }
    }
    l
}

fn do_join(
    mut l: Stream,
    left_idx: usize,
    mut r: Stream,
    right_idx: usize,
    output: &TableOutputStream,
    printer: &Printer,
) -> CrushResult<()> {
    let mut l_data: OrderedMap<Value, Vec<Row>> = OrderedMap::new();

    // Read left table into memory
    while let Some(row) = l.next_row()? {
        match l_data.entry(row.cells()[left_idx].clone()) {
            Entry::Occupied(o) => o.into_mut().push(row),
            Entry::Vacant(v) => v.insert(vec![row]),
        }
    }

    // Read one row at a time of right table, and join on the left table.
    while let Some(r_row) = r.next_row()? {
        l_data.get(&r_row.cells()[right_idx]).map(|l_rows| {
            for l_row in l_rows {
                printer.handle_error(output.send(combine(l_row, &r_row, right_idx)));
            }
        });
    }
    Ok(())
}

fn get_output_type(
    left_type: &[ColumnType],
    right_type: &[ColumnType],
    right_key_idx: usize,
) -> Result<Vec<ColumnType>, CrushError> {
    let mut combined = left_type.to_vec();
    combined.extend(
        right_type
            .iter()
            .enumerate()
            .filter(|(idx, _)| *idx != right_key_idx)
            .map(|(_, c)| c.clone()),
    );
    Ok(combined.as_slice().deduplicate_names())
}

/// A stream argument's own statically-known column list, if any -- same shape as
/// `union`'s own `stream_columns` helper.
fn stream_columns(value: &ArgumentValue) -> Option<Vec<ColumnType>> {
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

/// Computes `join`'s real output type: the combined, deduplicated columns of both
/// sides (via the already-existing `get_output_type`), once both sides' key columns
/// are resolved. Checks ahead of time what the runtime otherwise only discovers
/// mid-stream: exactly two arguments, both named, and -- for whichever side(s) have a
/// statically-known stream type -- that the named join key actually exists as a
/// column on that side, mirroring the runtime's own `left_stream.types().find(...)`
/// check. Falls back to `Unknown` whenever either side's stream type isn't statically
/// known, or its key hasn't been checked on both sides yet.
fn join_dynamic_output(
    _receiver: Option<ArgumentValue>,
    _input: PipeInputType,
    arguments: &[ValidationArgument],
) -> CrushResult<OutputType> {
    if arguments.len() != 2 {
        return command_error("Expected exactly two streams to join.");
    }
    let (Some(left_arg), Some(right_arg)) = (
        arguments[0].argument_type.as_deref(),
        arguments[1].argument_type.as_deref(),
    ) else {
        return command_error("Invalid inputs for joins.");
    };

    let left_columns = stream_columns(&arguments[0].value);
    let right_columns = stream_columns(&arguments[1].value);

    if let Some(c) = &left_columns {
        if c.as_slice().find(left_arg).is_err() {
            return arguments[0].error(format!("Unknown column `{}`.", left_arg));
        }
    }
    let right_idx = match &right_columns {
        Some(c) => match c.as_slice().find(right_arg) {
            Ok(idx) => Some(idx),
            Err(_) => return arguments[1].error(format!("Unknown column `{}`.", right_arg)),
        },
        None => None,
    };

    match (left_columns, right_columns, right_idx) {
        (Some(l), Some(r), Some(right_idx)) => Ok(OutputType::Known(ValueType::TableInputStream(
            get_output_type(&l, &r, right_idx)?,
        ))),
        _ => Ok(OutputType::Unknown),
    }
}

#[signature(
    stream.join,
    output = Unknown,
    dynamic_output = join_dynamic_output,
    short = "Join two streams together on the specified keys.",
    example = "join user=$(files) name=$($users.list)")]
#[allow(unused)]
pub struct Join {
    #[named()]
    #[description("fields to join.")]
    join: OrderedStringMap<Value>,
}

pub fn join(mut context: CommandContext) -> CrushResult<()> {
    context.arguments.check_len(2)?;
    let l = context.arguments.remove(0);
    let r = context.arguments.remove(0);
    match (
        l.argument_type,
        l.value.stream(context.command_handle())?,
        r.argument_type,
        r.value.stream(context.command_handle())?,
    ) {
        (Some(left_name), left_stream, Some(right_name), right_stream) => {
            let left_idx = left_stream.types().find(&left_name)?;
            let right_idx = right_stream.types().find(&right_name)?;

            let output_type =
                get_output_type(left_stream.types(), right_stream.types(), right_idx)?;
            let output = context.initialize_output(&output_type)?;

            do_join(
                left_stream,
                left_idx,
                right_stream,
                right_idx,
                &output,
                &context.global_state.printer(),
            )
        }
        (_, _, _, _) => command_error("Invalid inputs for joins."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::argument::SwitchStyle;
    use crate::lang::ast::source::{Source, SourceType};
    use std::sync::Arc;

    fn left_columns() -> Vec<ColumnType> {
        vec![
            ColumnType::new_from_string("user".to_string(), ValueType::String, "".to_string()),
            ColumnType::new_from_string("age".to_string(), ValueType::Integer, "".to_string()),
        ]
    }

    fn right_columns() -> Vec<ColumnType> {
        vec![
            ColumnType::new_from_string("name".to_string(), ValueType::String, "".to_string()),
            ColumnType::new_from_string("city".to_string(), ValueType::String, "".to_string()),
        ]
    }

    fn typed_arg(name: &str, t: ValueType) -> ValidationArgument {
        ValidationArgument {
            argument_type: Some(name.to_string()),
            switch_style: SwitchStyle::None,
            value: ArgumentValue::Type(t),
            source: Source::new(SourceType::Input, Arc::from("")),
        }
    }

    #[test]
    fn errors_on_wrong_argument_count() {
        let args = vec![typed_arg("user", ValueType::TableInputStream(left_columns()))];
        assert!(join_dynamic_output(None, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn errors_on_unknown_left_key() {
        let args = vec![
            typed_arg("nonexistent", ValueType::TableInputStream(left_columns())),
            typed_arg("name", ValueType::TableInputStream(right_columns())),
        ];
        assert!(join_dynamic_output(None, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn errors_on_unknown_right_key() {
        let args = vec![
            typed_arg("user", ValueType::TableInputStream(left_columns())),
            typed_arg("nonexistent", ValueType::TableInputStream(right_columns())),
        ];
        assert!(join_dynamic_output(None, PipeInputType::None, &args).is_err());
    }

    #[test]
    fn known_sides_give_a_known_combined_output() {
        let args = vec![
            typed_arg("user", ValueType::TableInputStream(left_columns())),
            typed_arg("name", ValueType::TableInputStream(right_columns())),
        ];
        match join_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Known(ValueType::TableInputStream(c)) => {
                // Left columns, plus right columns minus the join key.
                assert_eq!(c.len(), 3);
            }
            other => panic!("expected Known(TableInputStream), got {:?}", other),
        }
    }

    #[test]
    fn an_unresolved_side_is_unknown_not_an_error() {
        let args = vec![
            typed_arg("user", ValueType::TableInputStream(left_columns())),
            ValidationArgument {
                argument_type: Some("name".to_string()),
                switch_style: SwitchStyle::None,
                value: ArgumentValue::Unknown,
                source: Source::new(SourceType::Input, Arc::from("")),
            },
        ];
        match join_dynamic_output(None, PipeInputType::None, &args).unwrap() {
            OutputType::Unknown => {}
            other => panic!("expected Unknown, got {:?}", other),
        }
    }
}
